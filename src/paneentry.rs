//! `paddock pane` — everything that needs a terminal.
//!
//! The pane resolves its own environment (SPEC §7.2): only a selector crosses
//! the command line, so a resolved `OPENAI_API_KEY` from `.paddock.local.toml`
//! never appears in anyone's `ps auxww`. For a command entry the process then
//! **replaces itself**, so the pane *is* the command — signals, exit codes and
//! Ctrl-C all behave, with no supervising parent left behind.

use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::{Body, Config};
use crate::ctx::Runtime;
use crate::env::{Environment, ResolvedLink};
use crate::error::Result;
use crate::herdr::Client;
use crate::launcher;
use crate::picker::{self, Choice};
use crate::{bail, err};

const WATCH_ENV: &str = "PADDOCK_WATCH_JSON";

/// The most of a hook log `paddock.logs` reads into the pane.
///
/// SPEC §6 hands a hook the log file itself, so whatever it backgrounds keeps
/// appending to that file for the rest of its life — a dev server in a
/// crash-restart loop, a watcher at a megabyte a second — with paddock long
/// exited. `report` empties a log that outgrew its cap at the next event for
/// that worktree, and between events nothing bounds it at all, so the pane
/// reads the end rather than the whole: the end is where a failure is, and a
/// gigabyte of it is not something to pull into a pane process to find out.
const LOG_TAIL_BYTES: u64 = 4 * 1024 * 1024;

/// How much of the log a failed hand-run hook echoes into its own pane.
///
/// Smaller than [`LOG_TAIL_BYTES`], because this is not "show me the log" — it
/// is the last thing the hook said before it gave up, printed beside the
/// verdict so the popup answers the question it just raised. The whole log is
/// one `paddock.logs` away, and the hint printed under the echo names the file.
const HOOK_ECHO_BYTES: u64 = 16 * 1024;

pub fn run(rt: &Runtime) -> i32 {
    match dispatch(rt) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("\n  paddock: {e}\n");
            picker::pause();
            1
        }
    }
}

fn dispatch(rt: &Runtime) -> Result<i32> {
    let mode = std::env::var(launcher::MODE).unwrap_or_else(|_| "status".into());
    let root = std::env::current_dir()?;

    match mode.as_str() {
        "script" => script(rt, &root),
        "agent-shell" => shell(rt, &root, false),
        "shell" => shell(rt, &root, true),
        "pick-run" => pick_run(rt, &root),
        "pick-open" => pick_open(rt, &root),
        "status" => {
            status_report(rt, &root)?;
            picker::pause();
            Ok(0)
        }
        "logs" => {
            logs(rt, &root)?;
            picker::pause();
            Ok(0)
        }
        "forward" => {
            forward(rt, &root)?;
            picker::pause();
            Ok(0)
        }
        "hook" => hook(rt, &root),
        other => bail!("unknown pane mode {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Running a script — SPEC §7.2
// ---------------------------------------------------------------------------

fn script(rt: &Runtime, root: &Path) -> Result<i32> {
    let name =
        std::env::var(launcher::SCRIPT).map_err(|_| err!("{} is not set", launcher::SCRIPT))?;
    let ctx = crate::action::context(rt, root)?;
    let cfg = ctx.config()?;
    let script = cfg
        .scripts
        .get(&name)
        .ok_or_else(|| err!("no script named {name:?} in {}", crate::CONFIG_NAME))?;
    let Body::Command(command) = &script.body else {
        bail!("{name} is a prompt, which is launched by the action rather than the pane")
    };

    match &ctx.env {
        Some(env) => {
            wait_for_setup(rt, &ctx, cfg.hooks.timeout_ms);
            // SPEC §7.2: `exec` leaves nobody to print the banner, so the
            // watcher is forked first. It is one-shot and bounded, so it never
            // becomes the supervising parent this design rejects.
            if let Ok(links) = env.links(cfg) {
                spawn_watcher(rt, &links);
            }
            exec_command(command, root, Some(env))
        }
        None => {
            // §10 makes a cycle or an undefined reference a hard error, and an
            // unreadable ledger is not this checkout saying it has no block.
            // Falling through would answer a broken repo with the primary
            // checkout's answer and then start the dev server on the wrong port.
            if let Some(why) = ctx.env_problem() {
                bail!("{why}");
            }
            // SPEC §10: worktree events only fire for worktrees, so the primary
            // checkout has no block. Say so once, then get out of the way and
            // let `${WEB_PORT:-3000}` do its job.
            println!(
                "  paddock: no port block for {} — running with this command's own defaults.\n\
                 \x20 paddock allocates per worktree; `herdr worktree create` is what makes one.\n",
                root.display()
            );
            exec_command(command, root, None)
        }
    }
}

/// Setup can take minutes. Starting a dev server against a database that is
/// still coming up looks like a bug in the app, so the pane says what is
/// happening and waits rather than racing it. Ctrl-C is always available, and
/// the wait is bounded by the same `timeout_ms` the hook itself is.
///
/// The key comes from [`crate::action::Context::path_as_seen`] rather than the
/// pane's own cwd: keying on the resolved path would silently never match the
/// lock, on exactly the machines most likely to need this.
fn wait_for_setup(rt: &Runtime, ctx: &crate::action::Context, timeout_ms: u64) {
    let key = ctx.path_as_seen();

    if crate::alloc::held_by_live_process(&rt.state_dir, &key).is_none() {
        return;
    }
    println!("  paddock: setup is still running here. Waiting for it to finish — Ctrl-C to skip.");
    let _ = std::io::stdout().flush();

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        if crate::alloc::held_by_live_process(&rt.state_dir, &key).is_none() {
            println!("  paddock: setup finished.\n");
            return;
        }
    }
    println!("  paddock: setup is still running after {timeout_ms}ms; starting anyway.\n");
}

fn exec_command(command: &str, cwd: &Path, env: Option<&Environment>) -> Result<i32> {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command).current_dir(cwd);
    if let Some(env) = env {
        for (k, v) in env.vars() {
            cmd.env(k, v);
        }
    }
    Err(exec(cmd))
}

fn shell(rt: &Runtime, root: &Path, banner: bool) -> Result<i32> {
    let ctx = crate::action::context(rt, root)?;
    let mut cmd = Command::new(std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()));
    cmd.current_dir(root);

    match &ctx.env {
        Some(env) => {
            if banner {
                let block = ctx
                    .block()
                    .map(|b| format!("{}-{}", b.base, b.last()))
                    .unwrap_or_default();
                println!(
                    "  paddock: this shell has {}'s environment (ports {block}).\n",
                    ctx.ident.id
                );
            }
            // An agent about to be started here would otherwise run its first
            // command against a stack that is still coming up, the same way a
            // dev server would.
            let timeout = ctx
                .cfg
                .as_ref()
                .map(|c| c.hooks.timeout_ms)
                .unwrap_or(crate::config::DEFAULT_HOOK_TIMEOUT_MS);
            wait_for_setup(rt, &ctx, timeout);
            for (k, v) in env.vars() {
                cmd.env(k, v);
            }
        }
        None => {
            // The banner below is the primary checkout's "you have no block",
            // and a repo whose environment does not resolve is not that. Say
            // which it is even without the banner: an agent shell has nothing
            // else that would.
            if let Some(why) = ctx.env_problem() {
                println!("  paddock: {why}\n");
            } else if banner {
                println!(
                    "  paddock: no port block for {} — this shell has no injected environment.\n",
                    root.display()
                );
            }
        }
    }
    Err(exec(cmd))
}

/// Replace this process. Returns only on failure, since success never returns.
#[cfg(unix)]
fn exec(mut cmd: Command) -> crate::Error {
    use std::os::unix::process::CommandExt as _;
    let e = cmd.exec();
    err!("could not exec: {e}")
}

#[cfg(not(unix))]
fn exec(mut cmd: Command) -> crate::Error {
    match cmd.status() {
        Ok(_) => err!("exec is not available on this platform"),
        Err(e) => err!("could not run: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Pickers — SPEC §7.1
// ---------------------------------------------------------------------------

fn pick_run(rt: &Runtime, root: &Path) -> Result<i32> {
    let ctx = crate::action::context(rt, root)?;
    let cfg = ctx.config()?;
    let items: Vec<Choice> = cfg
        .scripts
        .values()
        .map(|s| Choice {
            key: s.name.clone(),
            label: s.display(),
            detail: Some(match (&s.body, s.slot) {
                (Body::Command(c), Some(n)) => format!("paddock.{n} · {c}"),
                (Body::Command(c), None) => c.clone(),
                (Body::Agent(a), Some(n)) => format!("paddock.{n} · {} prompt", a.kind),
                (Body::Agent(a), None) => format!("{} prompt", a.kind),
            }),
        })
        .collect();

    let Some(i) = picker::choose("paddock — run a script", &items)? else {
        return Ok(0);
    };
    let script = &cfg.scripts[i];
    let client = Client::connect(rt)?;
    let what = launcher::launch_script(&client, rt, cfg, script, root, ctx.env.as_ref())?;
    println!("\n  {what}");
    Ok(0)
}

fn pick_open(rt: &Runtime, root: &Path) -> Result<i32> {
    let ctx = crate::action::context(rt, root)?;
    let cfg = ctx.config()?;
    // Ahead of the match, so the honest "no port block" message below is only
    // ever reached by a checkout that genuinely has none.
    if let Some(why) = ctx.env_problem() {
        bail!("{why}");
    }
    let menu = openable(cfg, ctx.env.as_ref())?;
    if menu.open.is_empty() {
        if menu.declared.is_empty() {
            println!("\n  paddock: this repo declares no [links].\n");
        } else {
            println!(
                "\n  paddock: no port block for {} — every link here resolves against one, so\n\
                 \x20 there is nothing to open. paddock allocates per worktree; `herdr worktree\n\
                 \x20 create` is what makes one.\n\n  What this repo declares:\n",
                root.display()
            );
            for (label, url) in &menu.declared {
                println!("    {label:<24} {url}");
            }
            println!();
        }
        picker::pause();
        return Ok(0);
    }
    if !menu.declared.is_empty() {
        println!(
            "\n  paddock: no port block for {} — these resolve against one, so they are not in\n\
             \x20 the list below:\n",
            root.display()
        );
        for (label, url) in &menu.declared {
            println!("    {label:<24} {url}");
        }
    }
    let links = menu.open;

    let items: Vec<Choice> = links
        .iter()
        .map(|l| Choice {
            key: l.name.clone(),
            label: l.display(),
            detail: Some(l.url.clone()),
        })
        .collect();

    let Some(i) = picker::choose("paddock — open a link", &items)? else {
        return Ok(0);
    };
    let link = &links[i];

    match crate::links::open_url(&link.url, cfg.links.open)? {
        crate::links::OpenOutcome::Opened(with) => {
            println!("\n  opened {} with {with}", link.url);
        }
        crate::links::OpenOutcome::Printed => {
            println!("\n  {}\n", link.url);
            picker::pause();
        }
        crate::links::OpenOutcome::Disabled => {
            // `off` really does nothing: printing the url here would make it a
            // quieter `print` rather than an off switch, and someone who set it
            // did so because this machine should not act on links at all.
            println!("\n  [links] open = \"off\", so nothing was opened.\n");
            picker::pause();
        }
    }
    Ok(0)
}

/// What `paddock.open` may act on, decided per link rather than per checkout.
///
/// A `[links]` url that refers to something is a template until §4.3 resolves it
/// against a block, and the primary checkout never gets one (SPEC §10). There is
/// still something worth showing there — what the repo declared, as written —
/// but it is not a url: `http://localhost:$WEB_PORT` walks straight through
/// §7.6's guard, whose subject is schemes and confusable characters rather than
/// substitution, and opens a browser on that literal string. A url that refers
/// to nothing is in no such position, and one entry needing a block is no reason
/// to tell the user another one does.
#[derive(Default)]
struct Openable {
    /// Interpolated, or already literal, and re-guarded either way — the only
    /// shape §7.6's opener is ever handed.
    open: Vec<ResolvedLink>,
    /// The entries that need a block this checkout does not have. Each pair is
    /// how the picker would have labelled the link, and the template it
    /// declared.
    declared: Vec<(String, String)>,
}

fn openable(cfg: &Config, env: Option<&Environment>) -> Result<Openable> {
    let Some(env) = env else {
        let mut menu = Openable::default();
        for (name, l) in &cfg.links.entries {
            match ResolvedLink::literal(name, l) {
                Some(link) => menu.open.push(link),
                None => menu.declared.push((declared_label(l), l.url.clone())),
            }
        }
        return Ok(menu);
    };
    Ok(Openable {
        open: env.links(cfg)?,
        declared: Vec::new(),
    })
}

/// How the picker would have labelled a link it cannot offer.
fn declared_label(link: &crate::config::Link) -> String {
    match &link.icon {
        Some(i) => format!("{i} {}", link.label),
        None => link.label.clone(),
    }
}

// ---------------------------------------------------------------------------
// paddock.status — SPEC §9
// ---------------------------------------------------------------------------

pub fn status_report(rt: &Runtime, root: &Path) -> Result<()> {
    let ctx = crate::action::context(rt, root)?;
    report_to(&mut std::io::stdout(), rt, &ctx)
}

/// The report itself, over any writer, so the suite can read back what §9
/// actually says in the states it exists to explain — the same shape
/// [`announce`] uses to keep its readiness probe out of the assertions.
fn report_to(
    out: &mut dyn std::io::Write,
    rt: &Runtime,
    ctx: &crate::action::Context,
) -> Result<()> {
    let root = ctx.root.as_path();

    writeln!(
        out,
        "\n  paddock {}   plugin {}",
        crate::VERSION,
        rt.plugin_id
    )?;
    writeln!(out, "  worktree   {}", root.display())?;
    writeln!(out, "  identity   {}", ctx.ident.id)?;
    if !ctx.ident.canonical_resolved {
        writeln!(
            out,
            "             (path did not resolve; using its lexical form)"
        )?;
    }

    writeln!(out, "\n  config")?;
    for p in ctx.discovery.looked_at() {
        let mark = if p.is_file() { "found  " } else { "missing" };
        writeln!(out, "    {mark}  {}", p.display())?;
    }
    if let Some(e) = &ctx.cfg_error {
        writeln!(out, "\n  config error\n    {e}")?;
    }
    if ctx.cfg.as_ref().is_some_and(|c| c.local_tracked) {
        writeln!(
            out,
            "    warning: {} is tracked in git; it is meant to be untracked",
            crate::LOCAL_CONFIG_NAME
        )?;
    }
    if !ctx.discovery.found() {
        writeln!(
            out,
            "\n  paddock is not active here. Add {} to this repo to activate it.",
            crate::CONFIG_NAME
        )?;
        return Ok(());
    }

    writeln!(out, "\n  state      {}", rt.state_dir.display())?;
    writeln!(out, "  ledger     {}", rt.ledger_path().display())?;
    if let Some(e) = &ctx.ledger_error {
        writeln!(out, "\n  ledger error\n    {e}")?;
    }

    match (&ctx.entry, &ctx.cfg, &ctx.ledger_error) {
        (Some(e), _, _) => {
            writeln!(
                out,
                "\n  block      {}-{} ({} ports), claimed {}",
                e.base,
                e.base + e.size - 1,
                e.size,
                e.claimed_at
            )?;
            if !e.branch.is_empty() {
                writeln!(out, "  branch     {} (recorded for display only)", e.branch)?;
            }
        }
        // Nothing may report "no block" from a file it could not read.
        (None, _, Some(_)) => {
            writeln!(out, "\n  block      unknown; the ledger could not be read")?;
        }
        (None, Some(_), None) => {
            writeln!(
                out,
                "\n  block      none. Worktree events only fire for worktrees, so the primary\n\
                 \x20            checkout has no block and commands fall back to their own defaults."
            )?;
        }
        (None, None, None) => {}
    }

    if let Some(cfg) = &ctx.cfg {
        // The ports table needs the block and nothing else, and the scripts
        // list not even that. §9's report is worth most in the states that are
        // hardest to explain, and an `[env]` that does not resolve is one of
        // them: withholding the two sections that still have a true answer
        // leaves someone debugging a cycle unable to see which ports their
        // block maps to or which slot each script sits in.
        if let Some(block) = ctx.block().filter(|_| !cfg.ports.names.is_empty()) {
            writeln!(out, "\n  ports")?;
            for (name, off) in &cfg.ports.names {
                let port = block.base + off;
                // A connect, never a bind: asking "is this free?" would hold the
                // port for the length of the question (SPEC §5.4, §7.5).
                let live = crate::links::is_serving(port, Duration::from_millis(250));
                writeln!(
                    out,
                    "    {port}  {name:<20} {}",
                    if live { "listening" } else { "—" }
                )?;
            }
        }

        // Links and the dump below are the two sections that genuinely resolve
        // against `[env]`: §4.3 makes a url a template until it does.
        match ctx.env.as_ref().map(|env| env.links(cfg)) {
            Some(Ok(links)) if !links.is_empty() => {
                writeln!(out, "\n  links")?;
                for l in &links {
                    let mark = if l.primary { "*" } else { " " };
                    writeln!(out, "   {mark} {:<24} {}", l.display(), l.url)?;
                }
            }
            // A url is resolved and re-guarded per entry (§7.6), so one link can
            // fail where `[env]` itself resolved: a reference to a name nothing
            // defines, a scheme composed out of parts. Reading that as "no
            // links" prints a report identical to a repo that declares none, in
            // the one state §9's report exists to explain — while `paddock.open`,
            // one action away, refuses with the reason.
            Some(Err(e)) => writeln!(out, "\n  links error\n    {e}")?,
            _ => {}
        }

        if !cfg.scripts.is_empty() {
            writeln!(out, "\n  scripts")?;
            for s in cfg.scripts.values() {
                let slot = s
                    .slot
                    .map(|n| format!("paddock.{n}"))
                    .unwrap_or_else(|| "picker".into());
                writeln!(out, "    {:<12} {:<24} {slot}", s.name, s.display())?;
            }
        }

        if let Some(env) = &ctx.env {
            writeln!(out, "\n  environment")?;
            for (k, v) in env.vars() {
                // Values can be secrets from .paddock.local.toml, and this
                // report is printed into a pane someone may be sharing a
                // screen of.
                writeln!(out, "    {k}={}", redact(k, v))?;
            }
        }
    }

    // §4.9's rules need a block to resolve against, so this is the only place a
    // cycle or an undefined reference can surface — and the sections just above
    // that do need `[env]` are missing precisely because of it.
    if let Some(e) = &ctx.env_error {
        writeln!(out, "\n  environment error\n    {e}")?;
    }

    if let Some(log) = crate::report::latest_log(rt, &ctx.ident.id) {
        writeln!(out, "\n  last log   {}", log.display())?;
    }
    writeln!(out)?;
    Ok(())
}

/// Anything that looks like a credential is shown by shape, not by value.
///
/// `PADDOCK_*` is exempt: those are paddock's own contract, none of them can
/// hold a secret, and `PADDOCK_REPO_KEY` — a path — otherwise matches on "KEY"
/// and hides the very thing someone running `paddock.status` is checking.
fn redact(key: &str, value: &str) -> String {
    if key.starts_with("PADDOCK_") {
        return value.to_string();
    }
    let k = key.to_ascii_uppercase();
    let sensitive = ["SECRET", "TOKEN", "PASSWORD", "PASSWD", "KEY", "CREDENTIAL"]
        .iter()
        .any(|m| k.contains(m));
    if sensitive && !value.is_empty() {
        format!("<{} characters, hidden>", value.chars().count())
    } else {
        value.to_string()
    }
}

fn logs(rt: &Runtime, root: &Path) -> Result<i32> {
    let ctx = crate::action::context(rt, root)?;
    let Some(path) = crate::report::latest_log(rt, &ctx.ident.id) else {
        println!(
            "\n  No hook logs for {} yet.\n  paddock writes one per lifecycle event under {}\n",
            ctx.ident.id,
            rt.logs_dir().display()
        );
        return Ok(0);
    };
    println!("\n  {}\n", path.display());
    show_log(&mut std::io::stdout(), &path, LOG_TAIL_BYTES)?;
    Ok(0)
}

/// Put the end of a hook log in front of the reader.
///
/// A log is a byte sink, not a string: SPEC §6 makes it the hook's own stdout
/// and stderr, so what lands in it is whatever the repo's tooling emits — a
/// latin-1 filename, a spinner, a compiler's coloured diagnostics. Those two
/// descriptors share one open file description as well, so a block-buffered
/// flush can end mid-character and an unbuffered stderr line can land between
/// the halves. Decoding strictly puts an error where §9's account of the hook
/// should be, and takes paddock's own `running <hook>` and `exited 3` lines
/// down with it — the lines a reader came for. Lossy, so one odd byte costs one
/// character and nothing else.
fn show_log(out: &mut dyn std::io::Write, path: &Path, limit: u64) -> Result<()> {
    let (body, skipped) = tail_of(path, limit)?;
    if skipped > 0 {
        writeln!(out, "  … the first {skipped} bytes are not shown\n")?;
    }
    out.write_all(body.as_bytes())?;
    Ok(())
}

/// The last `limit` bytes of a file, as text, and how many bytes were left
/// behind. The cut is moved forward to the next line break, since it lands
/// mid-line — and, in any line holding more than ASCII, mid-character.
fn tail_of(path: &Path, limit: u64) -> Result<(String, u64)> {
    let mut f = std::fs::File::open(path)?;
    let over = f.metadata()?.len().saturating_sub(limit);
    if over > 0 {
        f.seek(std::io::SeekFrom::Start(over))?;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let start = if over > 0 {
        buf.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1)
    } else {
        0
    };
    Ok((
        String::from_utf8_lossy(&buf[start..]).into_owned(),
        over + start as u64,
    ))
}

// ---------------------------------------------------------------------------
// paddock.forward — SPEC §7.7
// ---------------------------------------------------------------------------

fn forward(rt: &Runtime, root: &Path) -> Result<i32> {
    let ctx = crate::action::context(rt, root)?;
    let cfg = ctx.config()?;
    let Some(block) = ctx.block() else {
        if let Some(e) = &ctx.ledger_error {
            println!("\n  This checkout's block is unknown: {e}\n");
            return Ok(0);
        }
        println!("\n  No port block for this checkout, so there is nothing to forward.\n");
        return Ok(0);
    };

    let host = match &cfg.remote.host {
        Some(h) => {
            // Guarded at load, and again here: this string is about to become a
            // command line a human is invited to paste.
            crate::links::guard_ssh_host(h)?;
            h.clone()
        }
        None => "<ssh-target>".to_string(),
    };

    let forwards = block
        .ports()
        .iter()
        .map(|p| format!("-L {p}:localhost:{p}"))
        .collect::<Vec<_>>()
        .join(" ");

    println!("\n  Run this on your laptop, not here:\n");
    println!("  ssh -N {forwards} {host}\n");
    if cfg.remote.host.is_none() {
        println!(
            "  Set the target once in {}, since it is a fact about your machine:\n",
            crate::LOCAL_CONFIG_NAME
        );
        println!("  [remote]\n  host = \"you@server\"\n");
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// Re-running a hook by hand
// ---------------------------------------------------------------------------

fn hook(rt: &Runtime, root: &Path) -> Result<i32> {
    let code = hook_report(&mut std::io::stdout(), rt, root)?;
    picker::pause();
    Ok(code)
}

/// What the popup says about a hand-run hook once it has run, over any writer —
/// the same shape [`report_to`] uses, and for the same reason: `picker::pause`
/// blocks on `stdin` until somebody presses Enter, which is not a thing the
/// suite can be asked to do.
///
/// A failed hook is answered with what it wrote, not only with how it ended.
/// SPEC §6 makes the hook's stdout and stderr the log file itself, so nothing it
/// printed passes through this pane on its own: an `exited 3` with nothing under
/// it names neither the reason nor anywhere to look for one, and this is the
/// surface a human reached by pressing `paddock.setup` and watching.
fn hook_report(out: &mut dyn std::io::Write, rt: &Runtime, root: &Path) -> Result<i32> {
    let which = std::env::var(launcher::ARG).unwrap_or_else(|_| "setup".into());
    let (path, outcome, rep) = run_declared_hook(rt, root, &which)?;
    writeln!(out, "\n  {} {}\n", path.display(), outcome.describe())?;
    if outcome.ok() {
        return Ok(0);
    }
    if let Some(log) = rep.log_path() {
        show_log(out, log, HOOK_ECHO_BYTES)?;
    }
    writeln!(out, "\n  {}\n", rep.log_hint())?;
    Ok(1)
}

/// Everything `paddock.setup` and `paddock.teardown` do that is not the
/// terminal: resolve the environment, take SPEC §5.3's worktree lock, run the
/// hook. Split out from the popup around it because the lock key is the part
/// with a wrong answer that nothing visible would ever show — a pane keyed on
/// its own `getcwd` runs a second setup hook beside the lifecycle event's,
/// against one port block, and prints exactly the same lines while it does.
///
/// The reporter comes back with the outcome because it is the only thing that
/// knows where the hook's output went (SPEC §9), and the caller is the one
/// deciding what a failure has to show.
fn run_declared_hook(
    rt: &Runtime,
    root: &Path,
    which: &str,
) -> Result<(PathBuf, launcher::HookOutcome, crate::report::Reporter)> {
    let ctx = crate::action::context(rt, root)?;
    let cfg = ctx.config()?;
    let Some(env) = &ctx.env else {
        match ctx.env_problem() {
            Some(why) => bail!("{why}"),
            None => bail!(
                "this checkout has no port block, so there is no environment to run a hook with"
            ),
        }
    };

    let path = match which {
        "setup" => cfg.hooks.setup.clone(),
        "teardown" => cfg.hooks.teardown.clone(),
        other => bail!("unknown hook {other:?}"),
    }
    .ok_or_else(|| err!("no [hooks] {which} is declared"))?;

    println!("\n  paddock: running {} ({which})\n", path.display());
    let mut rep = crate::report::Reporter::open(
        rt,
        &ctx.ident.id,
        &format!("manual-{which}"),
        rt.effective_workspace_id().as_deref(),
    );
    // Only paddock's own lines reach this pane while the hook runs:
    // `Reporter::open` echoes those to stderr, while the hook's stdout and
    // stderr are the log file itself (`Reporter::hook_output`) and never pass
    // through the reporter. The log is therefore where the output is, and the
    // reporter is what knows it.
    let out = run_hook_locked(
        &rt.state_dir,
        &ctx.path_as_seen(),
        &path,
        root,
        env,
        cfg.hooks.timeout_ms,
        &mut rep,
    )?;
    Ok((path, out, rep))
}

/// The worktree lock covers the hook and nothing past it.
///
/// SPEC §5.3 sizes that lock for a hook — up to `timeout_ms`, fifteen minutes
/// by default — and every lifecycle event for this worktree queues behind it.
/// A pane, unlike an event, does not exit when its work is done: it prints the
/// outcome and then holds the popup open on `stdin` until somebody presses
/// Enter, which may be tomorrow. A guard living as long as the pane would make
/// an unread popup indistinguishable from a wedged setup — the next
/// `worktree.opened` spins out `timeout_ms` plus the margin and then reports
/// "paddock: busy" — so the lock ends with the hook, which is the only thing
/// here that touches state anyone else can see. Anything added after this call
/// that does touch such state belongs inside it.
///
/// The key is the path Herdr reported, never the pane's own `getcwd`; `cwd`
/// stays `root`, the resolved path, because that is the directory the pane is
/// already in and the one certain to exist.
fn run_hook_locked(
    state_dir: &Path,
    worktree_as_seen: &Path,
    hook: &Path,
    cwd: &Path,
    env: &Environment,
    timeout_ms: u64,
    rep: &mut crate::report::Reporter,
) -> Result<launcher::HookOutcome> {
    let _guard = crate::alloc::worktree_lock(state_dir, worktree_as_seen, timeout_ms)?;
    launcher::run_hook(hook, cwd, env, timeout_ms, rep)
}

// ---------------------------------------------------------------------------
// The readiness watcher — SPEC §7.2, §7.5
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct WatchPlan {
    timeout_ms: u64,
    links: Vec<WatchLink>,
}

#[derive(Serialize, Deserialize)]
struct WatchLink {
    label: String,
    url: String,
    /// [`ResolvedLink::watch_port`]: the loopback port this link's readiness
    /// can be decided by, and `None` for a url naming a host §7.5's `connect`
    /// cannot reach — which is a link with nothing to wait for, not a link to
    /// wait on forever. The readiness question, not the display one, so
    /// `http://localhost` is watched on `:80` rather than announced the instant
    /// the pane starts.
    port: Option<u16>,
}

/// What each link is waited on, which is [`ResolvedLink::watch_port`] and never
/// the port §7.5 displays: `http://localhost` is served on `:80` whether or not
/// the repo wrote the number, and a plan that reads it as portless announces
/// that url in the instant the pane execs the dev command.
fn watch_plan(links: &[ResolvedLink]) -> WatchPlan {
    WatchPlan {
        timeout_ms: crate::config::DEFAULT_LINK_TIMEOUT_MS,
        links: links
            .iter()
            .map(|l| WatchLink {
                label: l.display(),
                url: l.url.clone(),
                port: l.watch_port(),
            })
            .collect(),
    }
}

/// Fork the banner watcher before `exec` replaces this process. It inherits the
/// pane's stdout, so what it prints lands in the pane the script is about to
/// take over.
fn spawn_watcher(rt: &Runtime, links: &[ResolvedLink]) {
    if links.is_empty() {
        return;
    }
    let Ok(json) = serde_json::to_string(&watch_plan(links)) else {
        return;
    };
    let Ok(exe) = rt.self_exe() else { return };

    let _ = Command::new(exe)
        .arg("watch")
        .env(WATCH_ENV, json)
        .stdin(Stdio::null())
        .spawn();
}

/// `paddock watch`: poll until a declared port answers, print the banner once,
/// then exit. Bounded on purpose — a service that never comes up leaves a child
/// that has already gone away rather than a supervisor.
pub fn watch() -> i32 {
    let Ok(json) = std::env::var(WATCH_ENV) else {
        return 0;
    };
    let Ok(plan) = serde_json::from_str::<WatchPlan>(&json) else {
        return 0;
    };
    let serving = |port: u16| crate::links::is_serving(port, Duration::from_millis(200));
    announce(&plan, &serving);
    0
}

/// The banner loop, with §7.5's readiness `connect` injected so the suite can
/// drive every path through it without a socket — the same shape
/// `links::open_url_with` uses to keep the suite from launching a browser.
/// Returns the labels it printed, in the order it printed them.
fn announce(plan: &WatchPlan, serving: &dyn Fn(u16) -> bool) -> Vec<String> {
    let width = plan
        .links
        .iter()
        .map(|l| l.label.chars().count())
        .max()
        .unwrap_or(0);

    // Each link waits for **its own** port. A repo whose API answers in a second
    // and whose dashboard takes twenty would otherwise have the dashboard's url
    // announced while nothing serves it — the false positive this whole
    // readiness design exists to prevent, reintroduced one link over.
    let mut pending: Vec<&WatchLink> = plan.links.iter().collect();
    // Whether there is anything here to gate on at all. A link with no local
    // port of its own rides along with the first link that does come up — the
    // right answer right until *no* link has one, when there is nothing to ride
    // and nothing to wait for: `pending` would never empty, the banner would
    // never print, and the watcher would hold the pane's stdout for the full
    // timeout to say nothing.
    let gated = plan.links.iter().any(|l| l.port.is_some());
    let deadline = Instant::now() + Duration::from_millis(plan.timeout_ms);
    let mut printed: Vec<String> = Vec::new();

    loop {
        let mut still = Vec::with_capacity(pending.len());
        for l in pending {
            let ready = match l.port {
                Some(p) => serving(p),
                None => !gated || !printed.is_empty(),
            };
            if ready {
                if printed.is_empty() {
                    println!();
                }
                // Full URLs, not abbreviated ports: Herdr renders no hyperlink
                // escape, but terminals that auto-detect a bare http:// make it
                // clickable themselves (SPEC §7.5).
                println!("  {:<width$}  {}", l.label, l.url, width = width);
                let _ = std::io::stdout().flush();
                printed.push(l.label.clone());
            } else {
                still.push(l);
            }
        }
        pending = still;

        if pending.is_empty() || Instant::now() >= deadline {
            // Whatever never answered gets no line; the pane's own output is
            // where the reason lives.
            break;
        }
        std::thread::sleep(Duration::from_millis(400));
    }

    if !printed.is_empty() {
        println!();
        let _ = std::io::stdout().flush();
    }
    printed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::testsupport::TempDir;
    use crate::alloc::Block;
    use crate::config::Discovery;
    use crate::env::Facts;

    fn watch_link(label: &str, port: Option<u16>) -> WatchLink {
        WatchLink {
            label: label.into(),
            url: format!("http://localhost/{label}"),
            port,
        }
    }

    const LINKED: &str = "version = 1\n\
                          [ports]\n\
                          names = [\"WEB_PORT\"]\n\
                          [links]\n\
                          dashboard = { url = \"http://localhost:$WEB_PORT\", label = \"Dashboard\", icon = \"🖥\" }\n\
                          docs = \"https://docs.example.com/guide\"\n";

    /// A repo on disk, because `[links]` only exists after §4.9's validation.
    fn linked_repo() -> (PathBuf, Config) {
        let dir =
            std::env::temp_dir().join(format!("paddock-open-{}", crate::util::unique_token()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::CONFIG_NAME), LINKED).unwrap();
        let cfg = crate::config::load(&Discovery::at(&dir)).unwrap();
        (dir, cfg)
    }

    /// The smallest environment a hook can be run with: no `[env]`, no ports.
    fn bare_environment(root: &Path) -> Environment {
        std::fs::write(root.join(crate::CONFIG_NAME), "version = 1\n").unwrap();
        let cfg = crate::config::load(&Discovery::at(root)).unwrap();
        Environment::build(
            &cfg,
            &Facts {
                event: String::new(),
                worktree: root.to_path_buf(),
                primary: root.to_path_buf(),
                branch: "main".into(),
                repo_key: "/repo/.git".into(),
                id: "reporting_platform_a3f19c22".into(),
                workspace_id: String::new(),
                block: Block {
                    base: 3100,
                    size: 10,
                },
                forced: false,
            },
        )
        .unwrap()
    }

    /// A ledger entry as `worktree.created` would have left it: keyed on the
    /// canonical path, which is how `action::context` looks it up, and
    /// remembering the spelling Herdr reported.
    fn record_block(state_dir: &Path, as_seen: &Path, base: u16, size: u16) {
        let canonical = std::fs::canonicalize(as_seen).expect("the fixture worktree must exist");
        let mut led = crate::alloc::Ledger::new();
        led.blocks.insert(
            crate::alloc::ledger::key_for(&canonical),
            crate::alloc::Entry {
                base,
                size,
                id: "reporting_platform_a3f19c22".into(),
                path_as_seen: as_seen.to_string_lossy().into_owned(),
                repo_key: "/repo/.git".into(),
                repo_root: "/repo".into(),
                branch: "main".into(),
                claimed_at: "2026-08-09T14:15:00Z".into(),
            },
        );
        led.save(&crate::alloc::ledger::ledger_path(state_dir))
            .unwrap();
    }

    /// A `paddock.setup` pane holds the worktree lock for exactly as long as
    /// the hook runs, at the key the lifecycle events use — and has given it
    /// back before it blocks on `stdin` waiting for Enter.
    #[cfg(unix)]
    #[test]
    fn a_manual_hook_holds_the_lock_for_the_hook_and_no_longer() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = TempDir::new("pane-hook-lock");
        let state = td.child_dir("state");
        let checkouts = td.child_dir("checkouts");
        td.child_dir("checkouts/art-902");
        let link = td.join("home-link");
        std::os::unix::fs::symlink(&checkouts, &link).unwrap();

        // What Herdr reports, versus what the pane's own `getcwd` answers.
        let as_seen = link.join("art-902");
        let cwd = std::fs::canonicalize(&as_seen).unwrap();
        assert_ne!(
            cwd, as_seen,
            "the fixture must actually go through a symlink"
        );

        let lock =
            crate::alloc::lock::lock_dir(&state, &crate::alloc::lock::worktree_lock_name(&as_seen));
        let witness = td.join("witness");
        let script = cwd.join("hook.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ -d '{}' ] && echo held > '{}'\nexit 0\n",
                lock.display(),
                witness.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let env = bare_environment(&cwd);
        let mut rep = crate::report::Reporter::silent();
        let out = run_hook_locked(&state, &as_seen, &script, &cwd, &env, 10_000, &mut rep).unwrap();

        assert!(out.ok(), "{}", out.describe());
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap_or_default().trim(),
            "held",
            "the hook ran without the lock the lifecycle events take"
        );
        assert!(
            !lock.exists(),
            "the pane still holds the worktree lock, and it has not even paused yet"
        );
    }

    /// SPEC §5.3: `paddock.setup` queues behind this worktree's lifecycle
    /// events, which key their lock on the path Herdr reported. A pane learns
    /// its root from `getcwd`, which has already resolved every symlink on the
    /// way — a symlinked home, `/tmp` on macOS — so keying there takes a
    /// *different* lock, both `mkdir`s succeed, and two copies of the repo's
    /// setup hook run side by side against one port block. The hook body is
    /// the only witness: both spellings name the same directory, and the pane
    /// prints the same lines either way.
    #[cfg(unix)]
    #[test]
    fn a_manual_hook_takes_the_lock_the_lifecycle_events_take() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = TempDir::new("pane-hook-key");
        let state = td.child_dir("state");
        let checkouts = td.child_dir("checkouts");
        td.child_dir("checkouts/art-902");
        let link = td.join("home-link");
        std::os::unix::fs::symlink(&checkouts, &link).unwrap();

        // What Herdr reports, versus what the pane's own `getcwd` answers.
        let as_seen = link.join("art-902");
        let cwd = std::fs::canonicalize(&as_seen).unwrap();
        assert_ne!(
            cwd, as_seen,
            "the fixture must actually go through a symlink"
        );
        let named = |p: &Path| {
            crate::alloc::lock::lock_dir(&state, &crate::alloc::lock::worktree_lock_name(p))
        };
        assert_ne!(
            named(&as_seen),
            named(&cwd),
            "the two spellings must derive different keys, or this proves nothing"
        );

        let witness = td.join("witness");
        let script = cwd.join("hook.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 [ -d '{}' ] && echo as-seen >> '{w}'\n\
                 [ -d '{}' ] && echo cwd >> '{w}'\n\
                 exit 0\n",
                named(&as_seen).display(),
                named(&cwd).display(),
                w = witness.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            cwd.join(crate::CONFIG_NAME),
            "version = 1\n[hooks]\nsetup = \"hook.sh\"\n",
        )
        .unwrap();
        record_block(&state, &as_seen, 3100, 10);

        let rt = Runtime::for_test(&state);
        let (path, out, _rep) = run_declared_hook(&rt, &cwd, "setup").unwrap();

        assert_eq!(path, script);
        assert!(out.ok(), "{}", out.describe());
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap_or_default().trim(),
            "as-seen",
            "the pane held a lock no lifecycle event for this worktree will ever take"
        );
    }

    /// SPEC §5.3: a pane about to start a dev server queues behind this
    /// worktree's setup hook, and the only thing that says whether one is
    /// running is the lock — held at the spelling Herdr reported. A pane learns
    /// its root from `getcwd`, which has resolved every symlink on the way, so
    /// asking about that spelling asks about a lock no lifecycle event for this
    /// worktree will ever take: the answer is always "free", the wait returns at
    /// once, and the pane execs `pnpm dev` against a database setup is still
    /// bringing up while printing exactly the lines it prints when the wait
    /// worked.
    #[cfg(unix)]
    #[test]
    fn a_pane_waits_on_the_lock_the_lifecycle_events_hold() {
        let td = TempDir::new("pane-wait-key");
        let state = td.child_dir("state");
        let checkouts = td.child_dir("checkouts");
        td.child_dir("checkouts/art-902");
        let link = td.join("home-link");
        std::os::unix::fs::symlink(&checkouts, &link).unwrap();

        // What Herdr reports, versus what the pane's own `getcwd` answers.
        let as_seen = link.join("art-902");
        let cwd = std::fs::canonicalize(&as_seen).unwrap();
        assert_ne!(
            cwd, as_seen,
            "the fixture must actually go through a symlink"
        );
        std::fs::write(cwd.join(crate::CONFIG_NAME), "version = 1\n").unwrap();
        record_block(&state, &as_seen, 3100, 10);

        let rt = Runtime::for_test(&state);
        let ctx = crate::action::context(&rt, &cwd).unwrap();
        assert_eq!(ctx.path_as_seen(), as_seen, "the fixture's ledger entry");

        // The setup hook's lock, exactly as `worktree.created` leaves it while
        // the hook runs.
        let held =
            crate::alloc::lock::lock_dir(&state, &crate::alloc::lock::worktree_lock_name(&as_seen));
        std::fs::create_dir_all(&held).unwrap();
        let releasing = held.clone();
        let setup = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            std::fs::remove_dir_all(&releasing).unwrap();
        });

        let started = Instant::now();
        wait_for_setup(&rt, &ctx, 20_000);
        let waited = started.elapsed();
        setup.join().unwrap();

        assert!(
            waited >= Duration::from_millis(300),
            "the pane started in {waited:?}, so it asked about a lock nothing holds"
        );
        assert!(
            waited < Duration::from_secs(10),
            "the pane waited {waited:?} for a lock that was given back"
        );
    }

    /// SPEC §6 makes the log the hook's own stdout and stderr, so it holds
    /// whatever the repo's tooling emits: a latin-1 filename, a spinner, half a
    /// character left by a buffered flush. Decoding it strictly answers
    /// `paddock.logs` with an error and nothing else — not the hook's output,
    /// and not paddock's own lines either, which is the whole of §9's promise
    /// for a hook that had no terminal.
    #[test]
    fn a_log_is_read_as_bytes_so_one_stray_one_cannot_blank_the_pane() {
        let td = TempDir::new("pane-logs-bytes");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        std::fs::write(wt.join(crate::CONFIG_NAME), "version = 1\n").unwrap();

        let rt = Runtime::for_test(&state);
        let id = crate::action::context(&rt, &wt).unwrap().ident.id;
        let dir = rt.logs_dir().join(&id);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("created-20260809-120000.log");
        let mut body = b"2026-08-09T00:00:00Z INFO running setup.sh\n".to_vec();
        body.extend_from_slice(b"wrote caf\xe9.txt\n");
        body.extend_from_slice(b"2026-08-09T00:00:01Z INFO setup.sh exited 0\n");
        std::fs::write(&path, &body).unwrap();
        assert!(
            std::str::from_utf8(&body).is_err(),
            "the fixture must not be valid UTF-8, or it proves nothing"
        );

        assert_eq!(
            logs(&rt, &wt).unwrap(),
            0,
            "one byte from a hook took the whole surface down"
        );

        let mut shown = Vec::new();
        show_log(&mut shown, &path, LOG_TAIL_BYTES).unwrap();
        let shown = String::from_utf8(shown).unwrap();
        assert!(shown.contains("running setup.sh"), "{shown}");
        assert!(shown.contains("setup.sh exited 0"), "{shown}");
        assert!(shown.contains("wrote caf"), "{shown}");
    }

    /// A hook's descendant keeps appending to the log for its whole life (SPEC
    /// §6) and nothing bounds the file between events, so the pane reads the
    /// end — where a failure is — rather than pulling all of it into memory.
    #[test]
    fn a_log_too_big_for_the_pane_is_shown_from_its_end() {
        let td = TempDir::new("pane-logs-tail");
        let path = td.join("created-20260809-120000.log");
        let mut body = String::new();
        for i in 0..400 {
            body.push_str(&format!("line {i} of a dev server that never stopped\n"));
        }
        std::fs::write(&path, &body).unwrap();

        let mut shown = Vec::new();
        show_log(&mut shown, &path, 1024).unwrap();
        let shown = String::from_utf8(shown).unwrap();
        assert!(shown.contains("line 399"), "{shown}");
        assert!(!shown.contains("line 0 of"), "{shown}");
        assert!(shown.contains("are not shown"), "{shown}");
        // The cut lands mid-line, and the line it lands in is not shown half.
        let first = shown.lines().nth(2).unwrap_or_default();
        assert!(first.starts_with("line "), "{first:?}");
    }

    /// A repo whose links are all external — `[links] docs = "https://…"` —
    /// declares no port for any of them, so there is nothing to gate on.
    #[test]
    fn a_plan_that_gates_on_nothing_announces_at_once_rather_than_waiting_out_its_timeout() {
        let plan = WatchPlan {
            timeout_ms: 5_000,
            links: vec![watch_link("docs", None), watch_link("dashboard", None)],
        };
        let probe = |p: u16| -> bool { panic!("readiness probed :{p}, which no link declared") };
        let started = Instant::now();
        let printed = announce(&plan, &probe);
        assert_eq!(printed, vec!["docs".to_string(), "dashboard".to_string()]);
        assert!(
            started.elapsed() < Duration::from_millis(1_000),
            "the watcher held the pane's stdout for its whole budget with nothing to wait for"
        );
    }

    #[test]
    fn a_portless_link_rides_along_with_a_ported_one_and_never_ahead_of_it() {
        // `timeout_ms: 0` is one pass, so this is the readiness decision alone.
        let plan = WatchPlan {
            timeout_ms: 0,
            links: vec![watch_link("dev", Some(3110)), watch_link("docs", None)],
        };
        assert!(
            announce(&plan, &|_: u16| false).is_empty(),
            "an external url announced a pane that had not come up"
        );
        assert_eq!(
            announce(&plan, &|_: u16| true),
            vec!["dev".to_string(), "docs".to_string()]
        );
    }

    /// SPEC §10 leaves the primary checkout without a block, so a url that
    /// resolves against one has nothing to resolve against there — but a url
    /// that resolves against nothing is not in that position, and one entry
    /// needing a block is no reason to answer `paddock.open` with a pane whose
    /// only content is a refusal that is untrue of the other.
    #[test]
    fn a_checkout_with_no_block_still_opens_what_needs_no_block() {
        let (dir, cfg) = linked_repo();
        let menu = openable(&cfg, None).unwrap();
        assert_eq!(
            menu.open.iter().map(|l| l.url.as_str()).collect::<Vec<_>>(),
            vec!["https://docs.example.com/guide"],
            "a url with no references is openable wherever it is read"
        );
        assert_eq!(menu.declared.len(), 1, "{:?}", menu.declared);
        assert_eq!(menu.declared[0].1, "http://localhost:$WEB_PORT");
        assert!(
            menu.declared[0].0.contains("Dashboard"),
            "{:?}",
            menu.declared[0].0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_block_is_what_turns_a_declared_link_into_something_openable() {
        let (dir, cfg) = linked_repo();
        let env = Environment::build(
            &cfg,
            &Facts {
                event: String::new(),
                worktree: dir.clone(),
                primary: dir.clone(),
                branch: "main".into(),
                repo_key: "k".into(),
                id: "repo_deadbeef".into(),
                workspace_id: "ws".into(),
                block: Block {
                    base: 3110,
                    size: 1,
                },
                forced: false,
            },
        )
        .unwrap();
        let menu = openable(&cfg, Some(&env)).unwrap();
        assert!(menu.declared.is_empty(), "{:?}", menu.declared);
        let dash = menu
            .open
            .iter()
            .find(|l| l.name == "dashboard")
            .expect("a block is what resolves the templates");
        assert_eq!(dash.url, "http://localhost:3110");
        assert_eq!(dash.port, Some(3110));
        crate::links::guard_url(&dash.url).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SPEC §7.2 answers readiness by connecting to `127.0.0.1:P`, so a link on
    /// another machine is not a question this one can answer however plainly it
    /// names a port. Gating on it would hold the whole plan — the local link's
    /// own line included — for the full timeout, and probing loopback for it
    /// would announce a dashboard on the evidence of some unrelated process.
    #[test]
    fn a_dashboard_on_another_machine_gates_nothing_and_still_gets_its_line() {
        let dir =
            std::env::temp_dir().join(format!("paddock-mixed-{}", crate::util::unique_token()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::CONFIG_NAME),
            "version = 1\n\
             [ports]\n\
             names = [\"WEB_PORT\"]\n\
             [links]\n\
             web = \"http://localhost:$WEB_PORT\"\n\
             grafana = \"https://grafana.internal:3000\"\n",
        )
        .unwrap();
        let cfg = crate::config::load(&Discovery::at(&dir)).unwrap();
        let env = Environment::build(
            &cfg,
            &Facts {
                event: String::new(),
                worktree: dir.clone(),
                primary: dir.clone(),
                branch: "main".into(),
                repo_key: "k".into(),
                id: "repo_deadbeef".into(),
                workspace_id: "ws".into(),
                block: Block {
                    base: 3110,
                    size: 1,
                },
                forced: false,
            },
        )
        .unwrap();
        let links = env.links(&cfg).unwrap();
        let plan = WatchPlan {
            timeout_ms: 5_000,
            links: links
                .iter()
                .map(|l| WatchLink {
                    label: l.name.clone(),
                    url: l.url.clone(),
                    port: l.watch_port(),
                })
                .collect(),
        };
        let probe = |p: u16| -> bool {
            assert_ne!(
                p, 3000,
                "readiness probed loopback for a port on grafana.internal"
            );
            p == 3110
        };
        let started = Instant::now();
        let mut printed = announce(&plan, &probe);
        printed.sort();
        assert_eq!(printed, vec!["grafana".to_string(), "web".to_string()]);
        assert!(
            started.elapsed() < Duration::from_millis(3_000),
            "the external link starved the banner for the rest of its budget"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// §9's report is worth most in the states that are hardest to explain, and
    /// an `[env]` that does not resolve is one of them. The ports table needs
    /// the block and nothing else, the scripts list not even that, so
    /// withholding them here leaves someone debugging a cycle without the two
    /// things they came to look up.
    #[test]
    fn a_broken_environment_withholds_only_the_sections_that_needed_it() {
        let td = TempDir::new("pane-status-cycle");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        std::fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n\
             [ports]\n\
             names = [\"WEB_PORT\", \"API_PORT\"]\n\
             [scripts]\n\
             dev = { command = \"pnpm dev\", slot = 1 }\n\
             [env]\n\
             A = \"$B\"\n\
             B = \"$A\"\n",
        )
        .unwrap();
        record_block(&state, &wt, 3110, 2);

        let rt = Runtime::for_test(&state);
        let ctx = crate::action::context(&rt, &wt).unwrap();
        let mut buf = Vec::new();
        report_to(&mut buf, &rt, &ctx).unwrap();
        let report = String::from_utf8(buf).unwrap();

        assert!(report.contains("reference cycle"), "{report}");
        assert!(report.contains("3110  WEB_PORT"), "{report}");
        assert!(report.contains("3111  API_PORT"), "{report}");
        assert!(report.contains("paddock.1"), "{report}");
        assert!(report.contains("dev"), "{report}");
        assert!(
            !report.contains("PADDOCK_ID="),
            "the environment dump is the one section that could not be built:\n{report}"
        );
    }

    /// §9's report is at its most valuable in the states that are hardest to
    /// explain, and a url that does not resolve is one of them: `[env]` itself
    /// is fine, so every other section is present and correct, and a report that
    /// simply omits the links reads exactly like a repo that declares none.
    /// `paddock.open` refuses with the reason one action away.
    #[test]
    fn a_link_that_did_not_resolve_is_reported_rather_than_left_out() {
        let td = TempDir::new("pane-status-link");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        std::fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n\
             [ports]\n\
             names = [\"WEB_PORT\"]\n\
             [links]\n\
             web = \"http://localhost:$TYPO_PORT\"\n",
        )
        .unwrap();
        record_block(&state, &wt, 3110, 2);

        let rt = Runtime::for_test(&state);
        let ctx = crate::action::context(&rt, &wt).unwrap();
        assert!(ctx.env.is_some(), "[env] itself resolves in this fixture");
        let mut buf = Vec::new();
        report_to(&mut buf, &rt, &ctx).unwrap();
        let report = String::from_utf8(buf).unwrap();

        assert!(report.contains("links error"), "{report}");
        assert!(report.contains("TYPO_PORT"), "{report}");
        // The sections that did not need the link are still there.
        assert!(report.contains("3110  WEB_PORT"), "{report}");
        assert!(report.contains("PADDOCK_ID="), "{report}");
    }

    /// A hand-run hook is watched: somebody pressed `paddock.setup` and is
    /// looking at the popup. SPEC §6 gives the hook the log file as its stdout
    /// and stderr, so nothing it printed reaches this pane on its own — and
    /// `exited 3` alone names neither the reason nor anywhere to find one.
    #[cfg(unix)]
    #[test]
    fn a_failed_hand_run_hook_shows_what_it_wrote_and_where_the_rest_is() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = TempDir::new("pane-hook-fail");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let script = wt.join("hook.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'compose: port 3110 is already allocated' >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            wt.join(crate::CONFIG_NAME),
            "version = 1\n[hooks]\nsetup = \"hook.sh\"\n",
        )
        .unwrap();
        record_block(&state, &wt, 3110, 2);

        let rt = Runtime::for_test(&state);
        let mut buf = Vec::new();
        let code = hook_report(&mut buf, &rt, &wt).unwrap();
        let shown = String::from_utf8(buf).unwrap();

        assert_eq!(code, 1, "{shown}");
        assert!(shown.contains("exited 3"), "{shown}");
        assert!(
            shown.contains("port 3110 is already allocated"),
            "the pane showed the verdict and none of the hook's own words:\n{shown}"
        );
        assert!(
            shown.contains(".log"),
            "nothing in the pane says where the rest of the output is:\n{shown}"
        );
    }

    /// SPEC §7.2's watch plan asks a different question about ports than §7.5's
    /// tab title does, and `http://localhost` is where they part: it is served
    /// on `:80` whether or not the repo wrote the number, so the banner has
    /// something to wait for — while displaying that number puts a port the repo
    /// never wrote, and that this worktree's block does not own, in front of a
    /// human.
    #[test]
    fn a_plan_waits_on_the_port_a_scheme_implies_even_though_nothing_displays_it() {
        let link = |u: &str| crate::config::Link {
            url: u.into(),
            label: "web".into(),
            icon: None,
            primary: true,
        };
        let links = vec![
            ResolvedLink::literal("web", &link("http://localhost")).unwrap(),
            ResolvedLink::literal("secure", &link("https://localhost/app")).unwrap(),
            ResolvedLink::literal("docs", &link("https://docs.example.com")).unwrap(),
        ];
        assert_eq!(
            links.iter().map(|l| l.port).collect::<Vec<_>>(),
            vec![None, None, None],
            "an implicit port is not one to display"
        );
        let plan = watch_plan(&links);
        assert_eq!(
            plan.links.iter().map(|l| l.port).collect::<Vec<_>>(),
            vec![Some(80), Some(443), None],
            "the banner printed before anything could have bound the port"
        );
    }

    #[test]
    fn credentials_are_shown_by_shape_rather_than_by_value() {
        assert_eq!(redact("WEB_PORT", "3110"), "3110");
        assert_eq!(redact("WEB_URL", "http://x"), "http://x");
        // Its name contains "KEY", and it is a path, not a credential.
        assert_eq!(redact("PADDOCK_REPO_KEY", "/repo/.git"), "/repo/.git");
        assert_eq!(redact("OPENAI_API_KEY", "sk-abc"), "<6 characters, hidden>");
        assert_eq!(redact("db_password", "hunter2"), "<7 characters, hidden>");
        assert_eq!(redact("SESSION_TOKEN", ""), "");
    }

    #[test]
    fn a_watch_plan_round_trips() {
        let plan = WatchPlan {
            timeout_ms: 1000,
            links: vec![WatchLink {
                label: "🖥 Dashboard".into(),
                url: "http://localhost:3110".into(),
                port: Some(3110),
            }],
        };
        let s = serde_json::to_string(&plan).unwrap();
        let back: WatchPlan = serde_json::from_str(&s).unwrap();
        assert_eq!(back.links[0].port, Some(3110));
        assert_eq!(back.links[0].url, "http://localhost:3110");
    }
}
