//! Thin argv dispatch. Every subcommand parses the environment, delegates to a
//! module, and exits — SPEC §3's "hook / action / pane are thin entrypoints".

use paddock::ctx::Runtime;
use paddock::{action, alloc, event, paneentry};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = Runtime::from_env();

    let code = match args.first().map(String::as_str) {
        Some("hook") => event::run(&rt),
        Some("action") => action::run(&rt),
        Some("pane") => paneentry::run(&rt),
        Some("watch") => paneentry::watch(),
        Some("startup") => startup(&rt),
        Some("status") => status(&rt),
        Some("--version") | Some("-V") | Some("version") => {
            println!("paddock {}", paddock::VERSION);
            0
        }
        _ => {
            usage();
            2
        }
    };
    std::process::exit(code);
}

/// Runs once per enabled plugin after session restore. Its whole job is SPEC
/// §5.5's `prune()`: a worktree removed with `git worktree remove` in a plain
/// shell never fires `worktree.removed`, and without this the ledger leaks
/// blocks until the range is exhausted.
fn startup(rt: &Runtime) -> i32 {
    match alloc::prune_only(&rt.state_dir) {
        Ok(pruned) if !pruned.is_empty() => {
            eprintln!(
                "paddock: released {} block(s) for worktrees that are gone",
                pruned.len()
            );
            0
        }
        Ok(_) => 0,
        Err(e) => {
            eprintln!("paddock startup: {e}");
            0
        }
    }
}

/// Not part of the plugin surface — the same report `paddock.status` shows, on
/// stdout, for when you are debugging from a shell rather than from Herdr.
fn status(rt: &Runtime) -> i32 {
    let root = match std::env::current_dir() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("paddock: {e}");
            return 1;
        }
    };
    match paneentry::status_report(rt, &root) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("paddock: {e}");
            1
        }
    }
}

fn usage() {
    eprintln!(
        "paddock {}\n\
         \n\
         paddock is a Herdr plugin; Herdr invokes these subcommands for you.\n\
         \n\
         \x20 hook       dispatch a worktree.created/opened/removed event\n\
         \x20 action     dispatch the action in HERDR_PLUGIN_ACTION_ID\n\
         \x20 pane       the pane entrypoint (PADDOCK_MODE selects what it is)\n\
         \x20 startup    prune ledger entries for worktrees that are gone\n\
         \x20 status     print this worktree's paddock status\n\
         \x20 watch      internal: the link-readiness banner watcher\n",
        paddock::VERSION
    );
}
