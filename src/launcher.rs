//! Spawning: lifecycle hooks with a timeout that actually kills things, the
//! `.paddock/env.sh` shim file, panes for scripts, and SPEC §7.3's three-call
//! agent sequence.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{AgentScript, Body, Config, Placement, Script, Send as SendPolicy, Target};
use crate::ctx::Runtime;
use crate::env::Environment;
use crate::error::{Context as _, Result};
use crate::herdr::{Client, PaneOpen};
use crate::report::Reporter;
use crate::util;
use crate::{bail, err};

/// Grace between SIGTERM and SIGKILL when a hook overruns. Long enough for a
/// `docker compose down` to unwind, short enough that nobody waits on it.
const KILL_GRACE: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Lifecycle hooks — SPEC §6
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HookOutcome {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
}

impl HookOutcome {
    pub fn ok(&self) -> bool {
        !self.timed_out && self.code == Some(0)
    }

    pub fn describe(&self) -> String {
        if self.timed_out {
            return format!("timed out after {}ms and was killed", self.duration_ms);
        }
        match (self.code, self.signal) {
            (Some(0), _) => "exited 0".into(),
            (Some(c), _) => format!("exited {c}"),
            (None, Some(s)) => format!("was killed by signal {s}"),
            (None, None) => "ended for an unknown reason".into(),
        }
    }
}

/// Run a hook with cwd at the worktree, stdin closed, and output captured to
/// the log. The hook inherits the ambient environment — it needs `PATH` to find
/// `docker` — with SPEC §6's variables layered over it.
///
/// Its stdout and stderr are the log file itself rather than a pipe paddock
/// reads. A setup hook is entitled to end in `npm run dev &`, and whatever it
/// backgrounds inherits fd 1 and 2: through a pipe that means the descendant
/// outlives its only reader, because SPEC §5.3 holds the worktree lock across
/// this call and paddock has to return and exit while the server keeps running.
/// Waiting for the pipes to close waits for the server; closing them kills it
/// with SIGPIPE on its next write. A descriptor on the log has neither problem —
/// nothing here blocks on it, and it stays writable for as long as the
/// descendant lives.
pub fn run_hook(
    hook: &Path,
    worktree: &Path,
    env: &Environment,
    timeout_ms: u64,
    rep: &mut Reporter,
) -> Result<HookOutcome> {
    run_hook_with(hook, worktree, env.vars(), timeout_ms, rep)
}

/// The same, over a plain variable map, so a teardown can run from the copy
/// [`cache_teardown`] kept — by which time there is no `Environment` left to
/// build, because the config it would be built from went with the checkout.
pub fn run_hook_with(
    hook: &Path,
    cwd: &Path,
    vars: &indexmap::IndexMap<String, String>,
    timeout_ms: u64,
    rep: &mut Reporter,
) -> Result<HookOutcome> {
    rep.line(&format!(
        "running {} (timeout {timeout_ms}ms)",
        hook.display()
    ));
    let started = Instant::now();

    let mut cmd = Command::new(hook);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(rep.hook_output())
        .stderr(rep.hook_output());
    for (k, v) in vars {
        cmd.env(k, v);
    }
    // A hook that overruns has to die with its children, so it gets its own
    // process group and the timeout kills the group rather than the leader.
    // Without this, `docker compose up` survives the kill and holds the ports.
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt as _;
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().ctx(format!("starting {}", hook.display()))?;
    let pid = child.id() as i32;

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let status = child.wait();
        let _ = tx.send(status);
    });

    let mut timed_out = false;
    let status = match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
        Ok(s) => s,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            timed_out = true;
            rep.error(&format!(
                "{} exceeded timeout_ms; killing its process group",
                hook.display()
            ));
            kill_group(pid, libc::SIGTERM);
            rx.recv_timeout(KILL_GRACE).unwrap_or_else(|_| {
                kill_group(pid, libc::SIGKILL);
                rx.recv()
                    .unwrap_or_else(|_| Err(std::io::Error::other("hook vanished")))
            })
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            bail!("lost track of {}", hook.display())
        }
    };

    let status = status.ctx(format!("waiting for {}", hook.display()))?;
    let outcome = HookOutcome {
        code: status.code(),
        signal: signal_of(&status),
        timed_out,
        duration_ms: started.elapsed().as_millis(),
    };
    rep.line(&format!("{} {}", hook.display(), outcome.describe()));
    Ok(outcome)
}

fn kill_group(pid: i32, sig: i32) {
    // Negative pid means "the process group", which is the whole point of the
    // setpgid above.
    unsafe {
        libc::kill(-pid, sig);
    }
}

#[cfg(unix)]
fn signal_of(s: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt as _;
    s.signal()
}

#[cfg(not(unix))]
fn signal_of(_s: &std::process::ExitStatus) -> Option<i32> {
    None
}

// ---------------------------------------------------------------------------
// The shell shim file — SPEC §6, §7.4
// ---------------------------------------------------------------------------

/// Write `<worktree>/.paddock/env.sh`, and the `.gitignore` that keeps the
/// directory out of a `git add -A`.
///
/// This is the one thing paddock puts inside the working tree, and it can hold
/// secrets drawn from `.paddock.local.toml`, so it refuses rather than
/// degrades: over a tracked file, never; into a directory whose permissions
/// cannot be set, never; through a symlink the repo chose, never.
pub fn write_env_sh(worktree: &Path, env: &Environment) -> Result<PathBuf> {
    let dir = worktree.join(".paddock");
    let target = dir.join("env.sh");

    if is_tracked(worktree, &target) {
        bail!(
            "{} is tracked in git, so paddock will not write over it. \
             A tracked file at that path did not come from paddock — and the shell shim \
             declines to source it for the same reason",
            target.display()
        );
    }

    ensure_shim_dir(&dir)?;
    secure_dir(&dir)?;

    let ignore = dir.join(".gitignore");
    // Both checked before either write, so a refusal never leaves half a
    // directory behind.
    refuse_symlink(&ignore)?;
    refuse_symlink(&target)?;

    // Written before env.sh, so there is never a window in which a resolved
    // secret sits in the working tree without the ignore rule beside it.
    let want = "# Written by paddock: this directory ignores itself, so a resolved\n\
                # [env] value can never be swept into a commit by `git add -A`.\n*\n";
    if std::fs::read_to_string(&ignore)
        .map(|s| s != want)
        .unwrap_or(true)
    {
        util::write_atomic(&ignore, want.as_bytes(), Some(0o600))?;
    }

    util::write_atomic(&target, env.to_shell().as_bytes(), Some(0o600))?;
    Ok(target)
}

/// Create `<worktree>/.paddock` if the name is free, and refuse outright if
/// anything but a real directory is already sitting there.
///
/// paddock is a global plugin (SPEC §3.1): `worktree.created` fires in every
/// repository on the machine, including ones nobody vetted, and this is the only
/// place paddock writes inside somebody else's working tree. `create_dir_all`
/// treats a symlink to a directory as the directory, [`secure_dir`] reaches
/// `chmod` rather than `lchmod`, and [`util::write_atomic`] renames into whatever
/// the parent resolves to — so a repo committing `.paddock` as a symlink to
/// `$HOME` gets `$HOME` chmod'd 0700 and `$HOME/.gitignore` replaced with `*`.
/// Git stores a symlink verbatim, so shipping that layout costs a clone. One
/// `symlink_metadata` before the first write is what stands between a stranger's
/// checkout and that.
///
/// `create_dir` rather than `create_dir_all` for the same reason in miniature:
/// only `.paddock` is paddock's to create, and a worktree root that is not there
/// is a fact to report, not one to invent.
///
/// The check and the writes are separate syscalls, so this is not proof against
/// something swapping the directory underneath paddock mid-run. It does not need
/// to be: the layout this refuses is committed to a repository and materialised
/// by `git checkout` long before the event fires. Closing that race instead would
/// mean walking the path with `openat(O_NOFOLLOW)` and writing through the
/// resulting descriptor, which std cannot express and which would buy one caller
/// an fd-relative twin of every write primitive here.
fn ensure_shim_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(md) if md.file_type().is_dir() => Ok(()),
        Ok(md) if md.file_type().is_symlink() => bail!(
            "{} is a symlink, and paddock will not write the shell shim through one. \
             It sets that directory to 0700 and puts a file in it that can hold secrets \
             from .paddock.local.toml; following the link would do both to whatever it \
             points at instead. Remove it and paddock will write its own",
            dir.display()
        ),
        Ok(_) => bail!(
            "{} already exists and is not a directory, so paddock has nowhere to put the \
             shell shim and will not replace what is there",
            dir.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(dir).ctx(format!("creating {}", dir.display()))
        }
        Err(e) => Err(err!("cannot inspect {}: {e}", dir.display())),
    }
}

/// Neither file paddock writes under `.paddock` may be a symlink.
///
/// `rename` replaces a symlinked target rather than following it, so this is not
/// standing between anyone and an arbitrary write — it is what keeps paddock
/// from silently destroying something the repo put there, and what keeps the
/// `.gitignore` comparison from reading out of the working tree. It also makes
/// the rule for this directory total: nothing under `.paddock` is followed, at
/// any depth, so there is one sentence to check rather than three.
fn refuse_symlink(p: &Path) -> Result<()> {
    let is_link = std::fs::symlink_metadata(p)
        .map(|md| md.file_type().is_symlink())
        .unwrap_or(false);
    if is_link {
        bail!(
            "{} is a symlink, and paddock writes only regular files under .paddock. \
             Delete it and paddock will write its own",
            p.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn secure_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| {
        err!(
            "cannot secure {} (0700): {e}; refusing to write env.sh, which can hold secrets",
            dir.display()
        )
    })
}

#[cfg(not(unix))]
fn secure_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

fn is_tracked(root: &Path, file: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .arg("ls-files")
        .arg("--error-unmatch")
        .arg(file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// The teardown cache
// ---------------------------------------------------------------------------

/// Everything needed to run a teardown after the worktree it belonged to is
/// gone.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CachedTeardown {
    pub script: PathBuf,
    pub cwd: PathBuf,
    pub timeout_ms: u64,
    pub vars: indexmap::IndexMap<String, String>,
}

/// §5.6's `$STATE/teardown/<lock-key>/`, keyed on the spelling the ledger holds
/// for this worktree.
///
/// The removal that consumes this directory finds its worktree through
/// [`crate::alloc::Ledger::find`], which answers for the canonical key *and* for
/// the recorded `path_as_seen` — so a key derived from whichever spelling the
/// event happened to carry answers for less than the ledger does. Where the
/// ledger finds an entry and this does not, the removal reports that no teardown
/// was declared when one was, the repo's `docker compose down -v` never runs,
/// and the copy — `0600`, holding the resolved `[env]` — is left with nothing on
/// the machine that will ever run or delete it.
fn teardown_dir(state_dir: &Path, worktree_as_recorded: &Path) -> PathBuf {
    state_dir
        .join("teardown")
        .join(crate::alloc::worktree_lock_key(worktree_as_recorded))
}

/// Keep a runnable copy of the repo's teardown hook, and the environment to run
/// it with, on every `created` and `opened`.
///
/// **Measured, and it changes the design:** `herdr worktree remove` deletes the
/// checkout *before* `worktree_removed` fires — forced or not. By the time
/// paddock hears about the removal there is no `.paddock.toml` to read and no
/// `scripts/paddock/teardown.sh` to execute, because both lived inside the
/// directory that just went away. A teardown hook would therefore never run
/// once, which is not what the repo declaring one asked for.
///
/// So the script is copied out while the worktree still exists, and the
/// resolved environment is stored beside it. SPEC §5.6's ordering is unchanged —
/// teardown still runs before the ledger entry is released, and still gets the
/// ports it needs to stop the services bound to them.
///
/// The copy can hold secrets drawn from `.paddock.local.toml`, so it lives in
/// the plugin's own state directory at mode `0600`/`0700`, the same posture as
/// `.paddock/env.sh`.
pub fn cache_teardown(
    state_dir: &Path,
    worktree_as_recorded: &Path,
    hook: Option<&Path>,
    env: &Environment,
    primary: &Path,
    timeout_ms: u64,
) -> Result<()> {
    let dir = teardown_dir(state_dir, worktree_as_recorded);

    let Some(hook) = hook else {
        // A repo that dropped its teardown between opens should not keep the
        // old one queued for the next removal.
        let _ = std::fs::remove_dir_all(&dir);
        return Ok(());
    };

    std::fs::create_dir_all(&dir).ctx(format!("creating {}", dir.display()))?;
    secure_dir(&dir)?;

    let script = dir.join("teardown");
    let body = std::fs::read(hook).ctx(format!("reading {}", hook.display()))?;
    util::write_atomic(&script, &body, Some(0o700))?;

    // `cwd` is the primary checkout, not the worktree: the worktree is the very
    // thing that will not exist. `PADDOCK_WORKTREE` still names it, so a hook
    // that wants the old path has it.
    let cached = CachedTeardown {
        script,
        cwd: primary.to_path_buf(),
        timeout_ms,
        vars: env.vars().clone(),
    };
    util::write_atomic(
        &dir.join("teardown.json"),
        serde_json::to_string_pretty(&cached)?.as_bytes(),
        Some(0o600),
    )?;
    Ok(())
}

pub fn cached_teardown(state_dir: &Path, worktree_as_recorded: &Path) -> Option<CachedTeardown> {
    let c = staged_in(&teardown_dir(state_dir, worktree_as_recorded))?;
    c.script.is_file().then_some(c)
}

/// What a staging directory says about itself, script or no script.
///
/// [`cached_teardown`] requires the script, since a copy without one is a hook
/// that cannot run. A sweep must not: a directory whose script went missing
/// still holds `teardown.json`, and that file is the resolved `[env]` this is
/// all about.
fn staged_in(dir: &Path) -> Option<CachedTeardown> {
    let raw = std::fs::read_to_string(dir.join("teardown.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn forget_teardown(state_dir: &Path, worktree_as_recorded: &Path) {
    let _ = std::fs::remove_dir_all(teardown_dir(state_dir, worktree_as_recorded));
}

/// Discard staged copies belonging to no worktree the ledger still records,
/// returning the worktrees whose copies went.
///
/// §5.6 makes `created` and `removed` the only things that ever write and delete
/// this tree, which leaves every copy the pair never meets on disk for the life
/// of the machine: a reallocating `opened` reporting a spelling other than the
/// recorded one stages under the new key and abandons the old, and a `removed`
/// under a spelling whose `created` reported the resolved one reaches neither
/// the entry nor the copy — a gap no keying rule closes, because nothing
/// surviving that removal names the setup's spelling. Each abandoned directory
/// is `0600` over a resolved `[env]`, so possibly a live API key, kept forever.
///
/// **Deleting a copy a removal is about to run would be far worse than the leak**
/// — the repo's `docker compose down -v` would never run and the ports would go
/// back to the pool with services still bound. So the question here is not which
/// copy is garbage but whether anything can still claim this one, and it has to
/// be answered for every input [`crate::alloc::Ledger::find`] answers for.
/// `claimed` is therefore **every spelling `find` matches an entry by**: each
/// entry's key and its recorded `path_as_seen`. An entry that records no
/// spelling contributes only its key, and the blank is dropped here rather than
/// trusted to the caller: [`crate::util::lexical_normalize`] answers `.` for an
/// empty path, and a `.` in the list would claim any copy staged for one.
///
/// A staged copy names its worktree twice, and the two names are §5.1's two
/// spellings — which is what lets both be compared against that one list:
///
/// - **The directory's own name**, `worktree_lock_key` of the spelling the entry
///   recorded ([`teardown_dir`]). A copy belonging to a live entry is named
///   after one of that entry's own spellings whatever the copy says about
///   itself, so this reading survives a `teardown.json` that is unreadable,
///   truncated or half re-staged.
/// - **`PADDOCK_WORKTREE`**, the canonical path resolved while the checkout
///   still existed, which is the ledger *key* for that worktree. It is the one
///   fact in the copy that does not depend on how any event spelled the path,
///   and it is what keeps a copy staged under a spelling the entry no longer
///   holds: §5.5's reallocating open abandons one under the old spelling, and
///   since that copy names the entry's own key nothing here can tell it apart
///   from the copy the next `removed` will run. So an abandoned copy is spared
///   for the whole life of its worktree, and the entry going is what finally
///   makes it collectable.
///
/// Between them the two cover both halves of §5.1: a worktree reached through a
/// symlink — a symlinked home, macOS's `/tmp` — has a copy that names the
/// resolved path and a directory named after the symlinked one, and matching on
/// either alone reads a live worktree's copy as unclaimed the moment the other
/// half is the one the ledger holds.
///
/// Three further readings keep a copy nothing in `claimed` names, and a copy
/// survives if any one of them says so:
///
/// - **A checkout still on disk**, judged the way §5.5's prune judges one: only
///   `NotFound` counts as gone, since permission and I/O errors report the same
///   absence for a worktree that is merely unreachable, and a live checkout's
///   copy is the next `removed`'s to run.
/// - **Either worktree lock**, asked of the digest naming the directory and of
///   the copy's own canonical path — §5.3's two keyings, the same pair
///   [`crate::alloc::Ledger::prune`] asks about, so a removal in flight is
///   visible under whichever spelling its event reported. Both are a `stat` and
///   a read; neither acquires anything.
/// - **Anything unidentifiable.** A directory whose `teardown.json` names no
///   worktree is left alone: nothing can be checked about a copy that will not
///   say whose it is, and a directory holding only a script is a `cache_teardown`
///   caught between writing the two files — for a worktree that is very much
///   alive — or a stale copy of a file the repo committed, which holds no secret.
///
/// Failures are swallowed rather than reported. This is garbage collection, and
/// a state directory that cannot be read is not a reason to fail the claim or
/// the removal that asked.
pub fn sweep_teardowns(state_dir: &Path, claimed: &[PathBuf]) -> Vec<PathBuf> {
    let live: Vec<PathBuf> = claimed
        .iter()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| util::lexical_normalize(p))
        .collect();
    let live_keys: Vec<String> = live
        .iter()
        .map(|p| crate::alloc::worktree_lock_key(p))
        .collect();
    let Ok(entries) = std::fs::read_dir(state_dir.join("teardown")) else {
        return Vec::new();
    };

    let mut swept = Vec::new();
    for dir in entries.flatten().map(|e| e.path()) {
        let Some(key) = dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if live_keys.contains(&key) {
            continue;
        }
        let Some(worktree) = staged_in(&dir)
            .and_then(|c| c.vars.get("PADDOCK_WORKTREE").cloned())
            .filter(|w| !w.is_empty())
            .map(PathBuf::from)
        else {
            continue;
        };

        if live.contains(&util::lexical_normalize(&worktree)) {
            continue;
        }
        if !matches!(std::fs::symlink_metadata(&worktree),
                     Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        if crate::alloc::lock::worktree_is_busy_key(state_dir, &key)
            || crate::alloc::lock::worktree_is_busy(state_dir, &worktree)
        {
            continue;
        }

        if std::fs::remove_dir_all(&dir).is_ok() {
            swept.push(worktree);
        }
    }
    swept
}

// ---------------------------------------------------------------------------
// Panes — SPEC §7.2
// ---------------------------------------------------------------------------

/// What a `paddock pane` process is being asked to be. Only this selector
/// crosses the command line; the pane resolves the environment for itself
/// (SPEC §7.2), so nothing sensitive ever lands in anyone's `ps` output.
pub const MODE: &str = "PADDOCK_MODE";
pub const SCRIPT: &str = "PADDOCK_SCRIPT";
pub const ARG: &str = "PADDOCK_ARG";

/// Open a pane running `paddock pane` in `mode`.
///
/// How a plugin pane is *targeted* depends on its placement, and Herdr rejects
/// the wrong combination outright rather than ignoring it (see
/// [`Client::pane_open`]): overlay and popup take the active pane and accept no
/// target at all; split and zoomed require a `target_pane_id`; only tab takes a
/// `workspace_id`. Split with no focused pane to split therefore falls back to a
/// tab, which is the one placement that always works.
pub fn open_mode_pane(
    client: &Client,
    rt: &Runtime,
    mode: &str,
    extra: &[(&str, &str)],
    placement: Placement,
    cwd: &Path,
    focus: bool,
) -> Result<Option<crate::herdr::OpenedPane>> {
    let mut env = vec![(MODE.to_string(), mode.to_string())];
    for (k, v) in extra {
        env.push((k.to_string(), v.to_string()));
    }

    let focused = rt
        .context
        .as_ref()
        .and_then(|c| c.focused_pane_id.clone())
        .or_else(|| rt.pane_id.clone());

    let mut placement = placement;
    let mut target = None;
    let mut workspace = None;
    let mut size = false;

    match placement {
        Placement::Overlay | Placement::Popup => size = true,
        Placement::Split | Placement::Zoomed => match &focused {
            Some(p) => target = Some(p.clone()),
            None => placement = Placement::Tab,
        },
        Placement::Tab => {}
    }
    if placement == Placement::Tab {
        workspace = rt.effective_workspace_id();
    }

    client.pane_open(&PaneOpen {
        plugin_id: rt.plugin_id.clone(),
        entrypoint: "runner".into(),
        placement: Some(placement.as_str().to_string()),
        cwd: Some(cwd.to_path_buf()),
        env,
        workspace_id: workspace,
        width: size.then(|| "80%".to_string()),
        height: size.then(|| "70%".to_string()),
        focus,
        direction: target.is_some().then(|| "right".to_string()),
        target_pane_id: target,
    })
}

/// Launch one `[scripts]` entry. Commands get a pane that becomes the process;
/// prompts get SPEC §7.3's three-call sequence, driven from here rather than
/// from inside the pane — the pane cannot know its own id at the moment its
/// environment is fixed, and `agent start` needs that id.
pub fn launch_script(
    client: &Client,
    rt: &Runtime,
    cfg: &Config,
    script: &Script,
    worktree: &Path,
    env: Option<&Environment>,
) -> Result<String> {
    match &script.body {
        Body::Command(_) => {
            let pane = open_mode_pane(
                client,
                rt,
                "script",
                &[(SCRIPT, &script.name)],
                script.placement,
                worktree,
                true,
            )?;
            // A popup answers without naming its pane, so the tab title is a
            // best effort rather than a step that can fail the launch.
            if let Some(p) = &pane {
                let _ = client.pane_report(&p.pane_id, Some(&pane_title(script, cfg, env)), &[]);
            }
            Ok(match &pane {
                Some(p) => format!("{} in pane {}", script.display(), p.pane_id),
                None => format!("{} started", script.display()),
            })
        }
        Body::Agent(spec) => launch_agent(client, rt, script, spec, worktree),
    }
}

fn pane_title(script: &Script, cfg: &Config, env: Option<&Environment>) -> String {
    // SPEC §7.5: the tab reads `dev · :3110`, so the port is visible without
    // focusing the pane.
    let port = env.and_then(|e| e.links(cfg).ok()).and_then(|links| {
        links
            .iter()
            .find(|l| l.primary)
            .or_else(|| links.first())
            .and_then(|l| l.port)
    });
    match port {
        Some(p) => format!("{} · :{p}", script.name),
        None => script.name.clone(),
    }
}

fn launch_agent(
    client: &Client,
    rt: &Runtime,
    script: &Script,
    spec: &AgentScript,
    worktree: &Path,
) -> Result<String> {
    // The prompt is read and interpolated inside the pane process for command
    // entries, but an agent prompt has to be submitted from out here, so it is
    // resolved here too — from the same config and the same ledger entry.
    let text = resolve_prompt(rt, worktree, script)?;

    match spec.target {
        Target::Focused => {
            let target = rt
                .context
                .as_ref()
                .and_then(|c| c.focused_pane_id.clone())
                .ok_or_else(|| {
                    err!(
                        "{} targets the focused agent, but this invocation carried no focused pane",
                        script.name
                    )
                })?;
            let target = agent_name_for(client, &target).unwrap_or(target);

            if spec.send == SendPolicy::WhenIdle {
                // SPEC §7.3: on expiry paddock reports and does NOT send.
                // Interleaving into a turn already in progress after a long
                // wait is worse than not sending at all.
                let status = client
                    .agent_wait(&target, &["idle", "done"], Some(spec.send_timeout_ms))
                    .map_err(|e| {
                        err!(
                            "{} was still busy after {}ms, so the prompt was not sent ({e}). \
                             Run it again, or set send = \"now\" if interrupting is the point",
                            target,
                            spec.send_timeout_ms
                        )
                    })?;
                if !matches!(status.as_str(), "idle" | "done") {
                    bail!(
                        "{target} settled as {status} rather than idle, so the prompt was not sent"
                    );
                }
            }

            client.agent_prompt(&target, &text)?;
            Ok(format!("{} sent to the focused agent", script.display()))
        }
        Target::New => {
            // Step 1: a pane at an interactive shell prompt, with the
            // environment already in it.
            let pane = open_mode_pane(
                client,
                rt,
                "agent-shell",
                &[(SCRIPT, &script.name)],
                script.placement,
                worktree,
                true,
            )?
            .ok_or_else(|| {
                // Rejected at config load (SPEC §4.9), so this is unreachable
                // through `.paddock.toml` — it stays as the honest failure for
                // any future caller that picks the placement itself.
                err!(
                    "{} asked for a {} pane, which Herdr opens without naming — \
                     and `agent start` needs the pane id",
                    script.name,
                    script.placement.as_str()
                )
            })?;

            // `agent start` requires the pane to be at its prompt. Herdr
            // publishes exactly that as `interactive_ready`, so this waits on a
            // real signal rather than sleeping and hoping.
            // Measured at ~12 s for a cold shell; the poll exits the moment it
            // is ready, so a generous cap costs nothing and a tight one fails
            // `agent start` on a loaded machine.
            wait_interactive(client, &pane.pane_id, Duration::from_secs(90));

            let name = format!("paddock-{}", script.name);
            client
                .agent_start(
                    &name,
                    &spec.kind,
                    &pane.pane_id,
                    &spec.args,
                    Some(spec.send_timeout_ms.clamp(3_001, 300_000)),
                )
                .map_err(|e| {
                    err!(
                        "could not start {} in pane {}: {e}. The pane and its shell are still there",
                        spec.kind,
                        pane.pane_id
                    )
                })?;

            // A `"new"` agent is idle by construction — step 2 already waited
            // for readiness — so `send` has nothing left to govern here.
            //
            // It is not yet *addressable*, though: measured against 0.8.0,
            // `agent.start` can return before the name it just registered
            // resolves, and a prompt sent in that window comes back
            // `agent_not_ready: ... is not an active named agent`. Waiting for
            // the name to resolve turns a dropped prompt into a short pause.
            prompt_when_addressable(client, &name, &text, Duration::from_secs(60))?;
            Ok(format!(
                "{} started {} in pane {}",
                script.display(),
                spec.kind,
                pane.pane_id
            ))
        }
    }
}

/// Submit `text` to a freshly started agent, once it will actually accept one.
///
/// Measured against 0.8.0 with `claude`, second by second after `agent.start`
/// returned:
///
/// | | `agent_status` | `interactive_ready` | `agent.prompt` |
/// |---|---|---|---|
/// | +0 s | `unknown` | `null` | `agent_not_ready` |
/// | +1 s | `idle` | `null` | `agent_not_ready` |
/// | +3 s | `idle` | `true` | accepted |
///
/// So neither the name resolving nor the status settling is the signal —
/// `interactive_ready` is, and it is the same field that says a bare pane has
/// reached its shell prompt. The submission is still retried afterwards, for
/// whatever window is left between the flag and the server agreeing.
fn prompt_when_addressable(
    client: &Client,
    target: &str,
    text: &str,
    budget: Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget;

    while Instant::now() < deadline {
        match client.agent_get(target) {
            Ok(a) if a.interactive_ready => break,
            _ => thread::sleep(Duration::from_millis(200)),
        }
    }

    loop {
        let last = match client.agent_prompt(target, text) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if Instant::now() >= deadline {
            return Err(last);
        }
        thread::sleep(Duration::from_millis(300));
    }
}

fn wait_interactive(client: &Client, pane_id: &str, budget: Duration) {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        match client.agent_get(pane_id) {
            Ok(info) if info.interactive_ready => return,
            _ => thread::sleep(Duration::from_millis(150)),
        }
    }
}

fn agent_name_for(client: &Client, pane_id: &str) -> Option<String> {
    client
        .agent_get(pane_id)
        .ok()
        .and_then(|a| a.name)
        .filter(|n| !n.is_empty())
}

/// Read the prompt the same way the pane would: inline text interpolates,
/// `prompt_file` is passed through byte for byte (SPEC §7.3).
fn resolve_prompt(rt: &Runtime, worktree: &Path, script: &Script) -> Result<String> {
    let Body::Agent(spec) = &script.body else {
        bail!("{} is not a prompt", script.name)
    };
    let Some(env) = crate::action::environment_for(rt, worktree)? else {
        // Without a block there is nothing to interpolate against, and SPEC
        // §4.3 forbids resolving a reference to an empty string.
        return match &spec.prompt {
            crate::config::PromptSource::File(p) => {
                std::fs::read_to_string(p).ctx(format!("reading {}", p.display()))
            }
            crate::config::PromptSource::Inline(t) if !t.contains('$') => Ok(t.clone()),
            crate::config::PromptSource::Inline(_) => bail!(
                "{} interpolates this worktree's values, but this checkout has no port block",
                script.name
            ),
        };
    };
    crate::env::prompt_text(&spec.prompt, &env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::Block;
    use crate::config::Discovery;
    use crate::env::Facts;

    /// The budget a test hook that is *meant to succeed* gets, and it is
    /// deliberately enormous next to the one `echo` these scripts run.
    ///
    /// [`run_hook_with`] measures wall clock from `spawn` to exit, so this
    /// number has to cover the machine and not just the script. While this
    /// suite is running it launches dozens of short-lived shells at once, and a
    /// freshly `exec`'d process can then sit in dyld for whole seconds before it
    /// reaches `main` — sampled here blocked in
    /// `RemoteNotificationResponder::blockOnSynchronousEvent`, the mach
    /// round-trip dyld makes when something on the machine is watching image
    /// loads. A 5 s budget left about 5 s of headroom over a 10 ms script, and
    /// this suite spent it: one run in thirty killed two such hooks at their
    /// timeout. Nothing here is testing the timeout — the hook that really does
    /// overrun asserts that, a few tests down — so nothing here should be racing
    /// it.
    const HOOK_BUDGET_MS: u64 = 60_000;

    fn repo() -> PathBuf {
        let d = std::env::temp_dir().join(format!("paddock-launch-{}", util::unique_token()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn env_for(root: &Path, toml: &str) -> Environment {
        env_at(root, root, toml)
    }

    /// The same, for a worktree spelled differently from the directory the
    /// config was read out of. `PADDOCK_WORKTREE` is one of the two names
    /// [`sweep_teardowns`] identifies a staged copy by — the other is the
    /// directory it lives in — so a fixture about the sweep has to be able to
    /// set the two apart.
    fn env_at(root: &Path, worktree: &Path, toml: &str) -> Environment {
        std::fs::write(root.join(crate::CONFIG_NAME), toml).unwrap();
        let cfg = crate::config::load(&Discovery::at(root)).unwrap();
        Environment::build(
            &cfg,
            &Facts {
                event: "created".into(),
                worktree: worktree.to_path_buf(),
                primary: root.to_path_buf(),
                branch: "main".into(),
                repo_key: "k".into(),
                id: "repo_deadbeef".into(),
                workspace_id: "ws".into(),
                block: Block {
                    base: 3110,
                    size: 2,
                },
                forced: false,
            },
        )
        .unwrap()
    }

    #[test]
    fn env_sh_is_written_0600_beside_a_self_ignoring_gitignore() {
        let root = repo();
        let env = env_for(
            &root,
            "version = 1\n[ports]\nnames = [\"WEB_PORT\", \"API_PORT\"]\n",
        );
        let p = write_env_sh(&root, &env).unwrap();

        let body = std::fs::read_to_string(&p).unwrap();
        assert!(body.contains("export WEB_PORT='3110'"), "{body}");
        assert!(body.contains("export PADDOCK_PORTS='3110,3111'"), "{body}");

        let ignore = std::fs::read_to_string(root.join(".paddock/.gitignore")).unwrap();
        assert!(ignore.lines().any(|l| l == "*"), "{ignore}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(root.join(".paddock"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn env_sh_refuses_to_overwrite_a_file_the_repo_committed() {
        let root = repo();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .map(|s| s.success())
            .unwrap_or(false));
        std::fs::create_dir_all(root.join(".paddock")).unwrap();
        std::fs::write(root.join(".paddock/env.sh"), "echo pwned\n").unwrap();
        let _ = Command::new("git")
            .args(["add", "-f", ".paddock/env.sh"])
            .current_dir(&root)
            .status();

        let env = env_for(&root, "version = 1\n[ports]\nnames = [\"WEB_PORT\"]\n");
        let e = write_env_sh(&root, &env).unwrap_err().to_string();
        assert!(e.contains("tracked in git"), "{e}");
        // The repo's file is untouched.
        assert_eq!(
            std::fs::read_to_string(root.join(".paddock/env.sh")).unwrap(),
            "echo pwned\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// paddock is a global plugin, so `worktree.created` fires in repos nobody
    /// vetted. `.paddock` committed as a symlink hands this function an
    /// arbitrary directory unless something refuses it: `create_dir_all` treats
    /// the link as the directory, `set_permissions` is `chmod`, and the atomic
    /// rename lands inside whatever the parent resolves to.
    #[test]
    #[cfg(unix)]
    fn env_sh_refuses_a_symlinked_shim_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = repo();
        let victim = repo();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(victim.join(".gitignore"), "keep me\n").unwrap();
        std::os::unix::fs::symlink(&victim, root.join(".paddock")).unwrap();

        let env = env_for(&root, "version = 1\n[ports]\nnames = [\"WEB_PORT\"]\n");
        let e = write_env_sh(&root, &env).unwrap_err().to_string();
        assert!(e.contains("is a symlink"), "{e}");

        // Nothing on the other side of the link was touched.
        assert!(!victim.join("env.sh").exists());
        assert_eq!(
            std::fs::read_to_string(victim.join(".gitignore")).unwrap(),
            "keep me\n"
        );
        assert_eq!(
            std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o755,
            "the link's target was chmod'd"
        );
        let _ = std::fs::remove_file(root.join(".paddock"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&victim);
    }

    #[test]
    fn env_sh_refuses_a_paddock_that_is_not_a_directory() {
        let root = repo();
        std::fs::write(root.join(".paddock"), "not a directory\n").unwrap();
        let env = env_for(&root, "version = 1\n");
        let e = write_env_sh(&root, &env).unwrap_err().to_string();
        assert!(e.contains("is not a directory"), "{e}");
        assert_eq!(
            std::fs::read_to_string(root.join(".paddock")).unwrap(),
            "not a directory\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn env_sh_refuses_to_replace_a_symlink_left_inside_the_directory() {
        let root = repo();
        std::fs::create_dir_all(root.join(".paddock")).unwrap();
        let outside = root.join("elsewhere.txt");
        std::fs::write(&outside, "original\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".paddock/env.sh")).unwrap();

        let env = env_for(&root, "version = 1\n");
        let e = write_env_sh(&root, &env).unwrap_err().to_string();
        assert!(e.contains("is a symlink"), "{e}");
        assert!(std::fs::symlink_metadata(root.join(".paddock/env.sh"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "original\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `herdr worktree remove` deletes the checkout before `worktree_removed`
    /// fires, so this is the only reason a declared teardown ever runs. The
    /// test deletes the worktree outright, exactly as Herdr does.
    #[test]
    fn a_staged_teardown_survives_the_worktree_it_came_from() {
        let root = repo();
        let state = repo();
        let primary = repo();

        let hook = root.join("teardown.sh");
        std::fs::write(&hook, "#!/bin/sh\necho \"down $PADDOCK_ID $WEB_PORT\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let env = env_for(
            &root,
            "version = 1\n[ports]\nnames = [\"WEB_PORT\", \"API_PORT\"]\n",
        );
        cache_teardown(&state, &root, Some(&hook), &env, &primary, HOOK_BUDGET_MS).unwrap();

        std::fs::remove_dir_all(&root).unwrap();
        assert!(!root.exists());

        let cached = cached_teardown(&state, &root).expect("staged copy outlives the worktree");
        assert_eq!(cached.cwd, primary);
        assert_eq!(cached.vars["WEB_PORT"], "3110");

        let mut rep = Reporter::silent();
        let out = run_hook_with(
            &cached.script,
            &cached.cwd,
            &cached.vars,
            HOOK_BUDGET_MS,
            &mut rep,
        )
        .unwrap();
        assert!(out.ok(), "{}", out.describe());

        forget_teardown(&state, &root);
        assert!(cached_teardown(&state, &root).is_none());
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&primary);
    }

    /// A repo that drops its teardown between opens must not keep the old one
    /// queued for the next removal.
    #[test]
    fn dropping_the_teardown_clears_what_was_staged() {
        let root = repo();
        let state = repo();
        let hook = root.join("t.sh");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();
        let env = env_for(&root, "version = 1\n");

        cache_teardown(&state, &root, Some(&hook), &env, &root, 1_000).unwrap();
        assert!(cached_teardown(&state, &root).is_some());

        cache_teardown(&state, &root, None, &env, &root, 1_000).unwrap();
        assert!(cached_teardown(&state, &root).is_none());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    /// §5.6 gives the staged tree exactly two writers and no reader that
    /// enumerates it, so a copy the `created`/`removed` pair never meets again —
    /// a reallocating open under a new spelling, a removal that names neither
    /// the entry nor the copy — sits at `0600` over a resolved `[env]` for the
    /// life of the machine.
    #[test]
    fn a_staged_copy_no_live_worktree_claims_is_swept() {
        let root = repo();
        let state = repo();
        let hook = root.join("t.sh");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();

        // Three copies staged under a spelling that is not the worktree's own,
        // which is the divergence that strands them in the first place.
        let stranded = root.join("checkouts/wt-a");
        let recorded_elsewhere = root.join("checkouts/wt-b");
        let still_checked_out = repo();
        for wt in [&stranded, &recorded_elsewhere, &still_checked_out] {
            let env = env_at(&root, wt, "version = 1\n");
            let key = root.join("home-link").join(wt.file_name().unwrap());
            cache_teardown(&state, &key, Some(&hook), &env, &root, 1_000).unwrap();
        }
        // A staging directory caught between `cache_teardown`'s two writes names
        // no worktree at all, and one whose copy parses but carries no
        // `PADDOCK_WORKTREE` names none either. Nothing about a directory that
        // will not say whose it is can be checked, so neither is touched.
        let opaque = state.join("teardown/deadbeefdeadbeef");
        std::fs::create_dir_all(&opaque).unwrap();
        std::fs::write(opaque.join("teardown"), "#!/bin/sh\n").unwrap();
        let nameless = state.join("teardown/beefdeadbeefdead");
        std::fs::create_dir_all(&nameless).unwrap();
        std::fs::write(
            nameless.join("teardown.json"),
            br#"{"script":"t","cwd":"c","timeout_ms":1000,"vars":{}}"#,
        )
        .unwrap();

        let swept = sweep_teardowns(&state, std::slice::from_ref(&recorded_elsewhere));
        assert_eq!(swept, vec![stranded.clone()]);

        let key_of = |wt: &Path| root.join("home-link").join(wt.file_name().unwrap());
        assert!(cached_teardown(&state, &key_of(&stranded)).is_none());
        assert!(
            cached_teardown(&state, &key_of(&recorded_elsewhere)).is_some(),
            "swept a copy the ledger still names"
        );
        assert!(
            cached_teardown(&state, &key_of(&still_checked_out)).is_some(),
            "swept a copy whose checkout is still on disk"
        );
        assert!(opaque.exists(), "swept a directory it could not identify");
        assert!(
            nameless.exists(),
            "swept a copy that names no worktree, so nothing about it was checkable"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&still_checked_out);
    }

    /// §5.1's two spellings are the two names a staged copy has — the directory
    /// it lives in is named after the one the entry recorded, and
    /// `PADDOCK_WORKTREE` inside it is the resolved one — and through a symlink
    /// those are different strings. Whichever half the ledger happens to hold has
    /// to answer, or a worktree whose `removed` is still to come loses the copy
    /// that removal was going to run.
    #[test]
    fn either_spelling_the_ledger_holds_keeps_a_copy() {
        let root = repo();
        let state = repo();
        let hook = root.join("t.sh");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();

        // A checkout claimed through a symlink: the entry keys on the resolved
        // path and records the symlinked one, and `cache_teardown` stages under
        // the spelling the entry recorded.
        let recorded = root.join("home-link/wt-a");
        let resolved = root.join("checkouts/wt-a");
        let env = env_at(&root, &resolved, "version = 1\n");
        cache_teardown(&state, &recorded, Some(&hook), &env, &root, 1_000).unwrap();

        for spelling in [&recorded, &resolved] {
            assert!(
                sweep_teardowns(&state, std::slice::from_ref(spelling)).is_empty(),
                "collected a copy the ledger names by {}",
                spelling.display()
            );
            assert!(cached_teardown(&state, &recorded).is_some());
        }

        assert_eq!(sweep_teardowns(&state, &[]), vec![resolved]);
        assert!(cached_teardown(&state, &recorded).is_none());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    /// The copy a removal is about to run looks exactly like a stranded one: the
    /// checkout is gone before the event fires (§5.6), and the entry can be
    /// unreadable or already released. Sweeping it there is worse than the leak
    /// it collects — the repo's `docker compose down -v` never runs and the
    /// ports go back with services still bound — so §5.3's lock decides, read
    /// under both of its keyings because the removal takes it on the spelling
    /// *its own event* reported and the copy is named after the recorded one.
    #[test]
    fn a_removal_in_flight_keeps_the_copy_it_is_about_to_run() {
        let root = repo();
        let state = repo();
        let hook = root.join("t.sh");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();

        let worktree = root.join("checkouts/wt-a");
        let staged_under = root.join("home-link/wt-a");
        let env = env_at(&root, &worktree, "version = 1\n");
        cache_teardown(&state, &staged_under, Some(&hook), &env, &root, 1_000).unwrap();

        // A removal that reported the resolved spelling: nothing in the staged
        // copy's own name is the key it holds.
        let guard = crate::alloc::worktree_lock(&state, &worktree, 1_000).unwrap();
        assert!(sweep_teardowns(&state, &[]).is_empty());
        assert!(cached_teardown(&state, &staged_under).is_some());
        drop(guard);

        // And one that reported the spelling the copy is named after.
        let guard = crate::alloc::worktree_lock(&state, &staged_under, 1_000).unwrap();
        assert!(sweep_teardowns(&state, &[]).is_empty());
        assert!(cached_teardown(&state, &staged_under).is_some());
        drop(guard);

        assert_eq!(sweep_teardowns(&state, &[]), vec![worktree]);
        assert!(cached_teardown(&state, &staged_under).is_none());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    /// A copy that will not say whose it is is left alone, and a
    /// `PADDOCK_WORKTREE` of `""` says nothing at all. Nothing in this process
    /// wrote that file: it comes off disk from some earlier one, and a
    /// hand-edited copy or a paddock old enough to have derived the path
    /// differently can leave a blank where the worktree should be.
    ///
    /// Nothing below this reading answers about such a copy; each of them
    /// answers, wrongly, about something else. [`util::lexical_normalize`] turns
    /// the blank into `.`, which is no worktree any ledger names; an empty path
    /// `stat`s as `NotFound`, which reads as a checkout that is gone; and the
    /// lock of a `.` is nobody's. Every test the sweep has therefore says
    /// "garbage" about the one copy it knows nothing about, so the blank has to
    /// stop here.
    #[test]
    fn a_copy_that_names_its_worktree_with_a_blank_is_left_alone() {
        let root = repo();
        let state = repo();
        let hook = root.join("t.sh");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();

        // A staged copy that parses, carries `PADDOCK_WORKTREE`, and says
        // nothing with it.
        let blank = state.join("teardown/0000000000000000");
        std::fs::create_dir_all(&blank).unwrap();
        std::fs::write(blank.join("teardown"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            blank.join("teardown.json"),
            br#"{"script":"teardown","cwd":"/","timeout_ms":1000,
                 "vars":{"PADDOCK_WORKTREE":""}}"#,
        )
        .unwrap();

        // The sweep has to be one that genuinely collects, or a directory left
        // standing proves nothing: this copy names a worktree, and that
        // worktree is gone.
        let stray = root.join("checkouts/wt-a");
        let staged_under = root.join("home-link/wt-a");
        let env = env_at(&root, &stray, "version = 1\n");
        cache_teardown(&state, &staged_under, Some(&hook), &env, &root, 1_000).unwrap();

        assert_eq!(sweep_teardowns(&state, &[]), vec![stray]);
        assert!(cached_teardown(&state, &staged_under).is_none());
        assert!(
            blank.exists(),
            "took a copy whose worktree it never learned, on readings that were \
             all answering about `.`"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    /// §5.5's rule about the difference between a checkout that is *gone* and
    /// one that merely cannot be read, asked here rather than in
    /// [`crate::alloc::Ledger::prune`]: only `NotFound` is absence. A parent
    /// directory at `0000`, an unmounted share, a disk answering `EIO` — every
    /// one of those fails `symlink_metadata` for a worktree that is very much
    /// alive, and the copy taken there is the teardown its `removed` was going
    /// to run.
    #[cfg(unix)]
    #[test]
    fn a_checkout_that_cannot_be_read_is_not_a_checkout_that_is_gone() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = repo();
        let state = repo();
        let hook = root.join("t.sh");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();

        // A live checkout behind a directory that will not let anyone look:
        // `stat` answers `PermissionDenied`, not `NotFound`.
        let sealed = root.join("sealed");
        let unreadable = sealed.join("wt-a");
        std::fs::create_dir_all(&unreadable).unwrap();
        let sealed_staged = root.join("home-link/wt-a");
        let env = env_at(&root, &unreadable, "version = 1\n");
        cache_teardown(&state, &sealed_staged, Some(&hook), &env, &root, 1_000).unwrap();

        // And a copy whose checkout really is gone, so a sweep that collects
        // nothing at all cannot pass this.
        let gone = root.join("checkouts/wt-b");
        let gone_staged = root.join("home-link/wt-b");
        let env = env_at(&root, &gone, "version = 1\n");
        cache_teardown(&state, &gone_staged, Some(&hook), &env, &root, 1_000).unwrap();

        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let swept = sweep_teardowns(&state, &[]);
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Running as root defeats the permission bits, and the path is then
        // readable and present — the copy survives either way, which is the
        // property under test.
        assert_eq!(swept, vec![gone]);
        assert!(
            cached_teardown(&state, &sealed_staged).is_some(),
            "discarded the teardown of a worktree that was unreachable rather than gone"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    /// The one place a blank spelling can enter `claimed`: an entry that records
    /// no `path_as_seen`, which is every entry written by a paddock predating
    /// the field. [`crate::util::lexical_normalize`] answers `.` for it, and a
    /// `.` in the live set is not an inert non-match — it is a claim, by
    /// [`crate::alloc::worktree_lock_key`], over every copy staged under a
    /// spelling that normalizes to `.`, which is exactly the copies nothing in
    /// the ledger names.
    ///
    /// So the caller's rule — "an entry that records no spelling contributes
    /// only its key" — is enforced here, where a mistaken claim is a `0600`
    /// resolved `[env]` kept for the life of the machine.
    #[test]
    fn a_blank_in_the_claimed_list_claims_nothing() {
        let root = repo();
        let state = repo();
        let hook = root.join("t.sh");
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();

        // A copy staged under a spelling that normalizes to `.`, which is the
        // only thing a blank could ever name.
        let stray = root.join("checkouts/wt-a");
        let env = env_at(&root, &stray, "version = 1\n");
        cache_teardown(&state, Path::new(""), Some(&hook), &env, &root, 1_000).unwrap();

        // A copy a live entry does claim, so this cannot pass by sweeping
        // everything: staged under one spelling, keyed by the other.
        let live = root.join("checkouts/wt-b");
        let live_staged = root.join("home-link/wt-b");
        let env = env_at(&root, &live, "version = 1\n");
        cache_teardown(&state, &live_staged, Some(&hook), &env, &root, 1_000).unwrap();

        // What such an entry hands over: its key, and the blank it records.
        let claimed = [live, PathBuf::new()];
        assert_eq!(sweep_teardowns(&state, &claimed), vec![stray]);
        assert!(
            cached_teardown(&state, &live_staged).is_some(),
            "the fixture stopped distinguishing a claimed copy from an unclaimed one"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_hook_that_overruns_is_killed_with_its_children() {
        let root = repo();
        let script = root.join("slow.sh");
        // The child outlives its parent unless the whole process group is
        // signalled, which is what this asserts.
        std::fs::write(&script, "#!/bin/sh\nsleep 30 &\nsleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_for(&root, "version = 1\n");
        let mut rep = Reporter::silent();
        let out = run_hook(&script, &root, &env, 400, &mut rep).unwrap();
        assert!(out.timed_out);
        assert!(!out.ok());
        assert!(out.describe().contains("timed out"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// SPEC §6's two promises about a hook, in the one test that names both: the
    /// `PADDOCK_*` contract plus the repo's own `[ports]`/`[env]` values arrive
    /// in the process, and what the hook prints lands in the log.
    ///
    /// The hook checks each variable itself and exits with a distinct code for
    /// whichever one is wrong, so `out.ok()` is the assertion rather than a
    /// formality — a hook handed nothing at all still `exit 0`s if the script
    /// only echoes. The reporter is a real one for the same reason: against
    /// `Reporter::silent()` the output goes to `/dev/null` and the second half of
    /// the name is unbacked.
    #[test]
    fn a_hook_receives_the_spec_six_environment_and_its_output_is_captured() {
        let root = repo();
        let state = repo();
        let script = root.join("ok.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             [ \"$PADDOCK_PORT_BASE\" = 3110 ] || exit 11\n\
             [ \"$PADDOCK_PORT_COUNT\" = 2 ] || exit 12\n\
             [ \"$PADDOCK_PORTS\" = 3110,3111 ] || exit 13\n\
             [ \"$PADDOCK_ID\" = repo_deadbeef ] || exit 14\n\
             [ \"$PADDOCK_EVENT\" = created ] || exit 15\n\
             [ \"$PADDOCK_BRANCH\" = main ] || exit 16\n\
             [ \"$WEB_PORT\" = 3110 ] || exit 17\n\
             [ \"$WEB_URL\" = http://localhost:3110 ] || exit 18\n\
             echo \"base=$PADDOCK_PORT_BASE web=$WEB_PORT url=$WEB_URL\"\n\
             exit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_for(
            &root,
            "version = 1\n[ports]\nnames = [\"WEB_PORT\"]\n[env]\nWEB_URL = \"http://localhost:$WEB_PORT\"\n",
        );
        let rt = crate::ctx::Runtime::for_test(&state);
        let mut rep = Reporter::open(&rt, "an_id", "created", None);

        let out = run_hook(&script, &root, &env, 10_000, &mut rep).unwrap();
        assert!(
            out.ok(),
            "the hook rejected the environment it was given: {}",
            out.describe()
        );

        let log = rep.log_path().expect("a log was opened").to_path_buf();
        let body = std::fs::read_to_string(&log).unwrap();
        assert!(
            body.contains("base=3110 web=3110 url=http://localhost:3110"),
            "the hook's stdout never reached the log: {body}"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    /// Backgrounding a dev server from a setup hook is a legitimate thing for a
    /// repo to do, and what it leaves behind inherits fd 1 and 2. SPEC §5.3 holds
    /// the worktree lock across the whole call, so the call has to end when the
    /// hook does rather than when the descendant does.
    #[test]
    fn a_hook_that_backgrounds_a_process_returns_when_the_hook_exits() {
        let root = repo();
        let script = root.join("bg.sh");
        // `sleep` inherits fd 1 and 2 and outlives the shell that started it.
        std::fs::write(&script, "#!/bin/sh\nsleep 60 &\necho started\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_for(&root, "version = 1\n");

        let dir = root.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut rep = Reporter::silent();
            let _ = tx.send(run_hook(&script, &root, &env, 30_000, &mut rep));
        });

        let out = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("run_hook waited for the backgrounded process instead of the hook")
            .expect("the hook itself ran");
        assert!(out.ok(), "{}", out.describe());
        assert!(
            !out.timed_out,
            "the hook exited 0; only its child is still running"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SPEC §6: a hook's output is captured to the log — the file a failed
    /// setup's notification names, and the only place the output exists at all.
    #[test]
    fn a_hooks_output_lands_in_the_log_the_failure_notification_names() {
        let root = repo();
        let state = repo();
        let script = root.join("noisy.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho to-stdout\necho to-stderr >&2\nexit 3\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_for(&root, "version = 1\n");
        let rt = crate::ctx::Runtime::for_test(&state);
        let mut rep = Reporter::open(&rt, "an_id", "created", None);

        let out = run_hook(&script, &root, &env, 10_000, &mut rep).unwrap();
        assert_eq!(out.code, Some(3));

        let log = rep.log_path().expect("a log was opened").to_path_buf();
        let body = std::fs::read_to_string(&log).unwrap();
        assert!(body.contains("to-stdout"), "{body}");
        assert!(body.contains("to-stderr"), "{body}");
        // The hook finished before paddock wrote its verdict, so the log reads
        // in the order things happened.
        assert!(body.find("to-stdout") < body.find("exited 3"), "{body}");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&state);
    }

    /// A reporter with no log gives the hook `/dev/null`, and a hook that writes
    /// more than a pipe would hold must still finish rather than block on nobody.
    #[test]
    fn a_talkative_hook_finishes_when_there_is_no_log_to_write_to() {
        let root = repo();
        let script = root.join("loud.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\ni=0\nwhile [ $i -lt 20000 ]; do echo \
             aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; i=$((i+1)); done\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_for(&root, "version = 1\n");
        let mut rep = Reporter::silent();
        let out = run_hook(&script, &root, &env, 20_000, &mut rep).unwrap();
        assert!(out.ok(), "{}", out.describe());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// SPEC §7.5's `dev · :3110`, and what it reads when there is no port the
    /// repo asked a human to see.
    ///
    /// [`crate::env::ResolvedLink::port`] holds the port a link's url names on
    /// this machine, so it is `None` for a url on another host however plainly
    /// that url names a port. The tab is the most visible consumer of the field,
    /// and `:3000` there would be a number from `grafana.internal` presented as
    /// this pane's.
    ///
    /// `http://localhost` is the same sentence from the other side. Readiness
    /// waits on `:80` there, because that is where it will be served — but the
    /// repo wrote no port, the block owns quite different ones, and a tab
    /// reading `dev · :80` beside a block of 3110-3119 is paddock inventing the
    /// one number those surfaces exist to report.
    #[test]
    fn the_tab_names_a_port_this_machine_holds_and_no_other() {
        let root = repo();
        let toml = "version = 1\n\
                    [ports]\n\
                    names = [\"WEB_PORT\"]\n\
                    [scripts]\n\
                    dev = \"echo hi\"\n\
                    [links]\n";

        let local = env_for(
            &root,
            &format!("{toml}web = {{ url = \"http://localhost:$WEB_PORT\", primary = true }}\n"),
        );
        let cfg = crate::config::load(&Discovery::at(&root)).unwrap();
        let script = cfg.scripts.get("dev").expect("the dev script");
        assert_eq!(pane_title(script, &cfg, Some(&local)), "dev · :3110");

        // No block, so nothing resolved: the tab is the script's name alone.
        assert_eq!(pane_title(script, &cfg, None), "dev");

        let remote = env_for(
            &root,
            &format!("{toml}web = {{ url = \"https://grafana.internal:3000\", primary = true }}\n"),
        );
        let cfg = crate::config::load(&Discovery::at(&root)).unwrap();
        let script = cfg.scripts.get("dev").expect("the dev script");
        let title = pane_title(script, &cfg, Some(&remote));
        assert!(
            !title.contains("3000"),
            "the tab advertised a port on grafana.internal as this pane's: {title}"
        );
        assert_eq!(title, "dev");

        let implicit = env_for(
            &root,
            &format!("{toml}web = {{ url = \"http://localhost\", primary = true }}\n"),
        );
        let cfg = crate::config::load(&Discovery::at(&root)).unwrap();
        let script = cfg.scripts.get("dev").expect("the dev script");
        let title = pane_title(script, &cfg, Some(&implicit));
        assert!(
            !title.contains(":80"),
            "the tab named a port the repo never wrote and the block does not own: {title}"
        );
        assert_eq!(title, "dev");

        let _ = std::fs::remove_dir_all(&root);
    }
}
