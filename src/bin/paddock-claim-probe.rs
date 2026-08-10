//! A fixed-argv harness for SPEC §12's lock-contention test, and nothing else.
//!
//! §12 requires N *real processes* racing on one state directory — threads will
//! not do, because they share a pid and that defeats the liveness check the
//! worktree lock depends on. The main binary's argv belongs to the entrypoint
//! layer, so the test drives this instead: one claim, one line of output, exit.
//!
//! ```text
//! paddock-claim-probe <state_dir> <worktree_path> <block_size> <range_start> <range_end>
//! ```
//!
//! It prints `<base> <size>` on stdout, and takes the worktree lock around the
//! claim exactly as a hook would, so the test exercises §5.3's lock ordering
//! rather than the ledger lock alone.

use std::path::PathBuf;
use std::process::ExitCode;

use paddock::alloc::{claim, worktree_lock, ClaimRequest, RealProbe};
use paddock::util;

const USAGE: &str =
    "usage: paddock-claim-probe <state_dir> <worktree_path> <block_size> <range_start> <range_end>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 5 {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }

    let state_dir = PathBuf::from(&args[0]);
    let worktree = PathBuf::from(&args[1]);
    let nums: Vec<u16> = match args[2..].iter().map(|s| s.parse::<u16>()).collect() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("paddock-claim-probe: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    // The caller's job per §5.1: resolve the canonical path, falling back to a
    // lexical normalization when the directory is already gone.
    let canonical =
        std::fs::canonicalize(&worktree).unwrap_or_else(|_| util::lexical_normalize(&worktree));

    let req = ClaimRequest {
        worktree_as_seen: worktree.clone(),
        canonical,
        id: format!(
            "probe_{}",
            &util::sha256_hex(worktree.to_string_lossy().as_bytes())[..8]
        ),
        block_size: nums[0],
        range_start: nums[1],
        range_end: nums[2],
        repo_key: format!("{}/.git", worktree.display()),
        repo_root: worktree.to_string_lossy().into_owned(),
        branch: "contention".into(),
    };

    // Worktree lock first, ledger lock inside — the invariant of §5.3.
    let _worktree_guard = match worktree_lock(&state_dir, &worktree, 60_000) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("paddock-claim-probe: {e}");
            return ExitCode::FAILURE;
        }
    };

    match claim(&state_dir, &req, &RealProbe) {
        Ok(result) => {
            println!("{} {}", result.block.base, result.block.size);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("paddock-claim-probe: {e}");
            ExitCode::FAILURE
        }
    }
}
