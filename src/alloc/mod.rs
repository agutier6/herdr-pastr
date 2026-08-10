//! Port allocation — SPEC §5. The hardest part of paddock, and the reason
//! nothing off the shelf works.
//!
//! Four files in dependency order: [`probe`] answers "is this port free?",
//! [`lock`] owns the two lock scopes and the break dance between them,
//! [`ledger`] owns `ports.json` — and asks [`lock`] the one question §5.6 forces
//! on it, whether a worktree is mid-removal — and [`claim`] is §5.5's algorithm
//! driving all three.
//!
//! One ordering invariant runs through the whole module, from §5.3: **worktree
//! lock first, ledger lock inside**. [`claim::claim`] takes the ledger lock
//! itself and expects its caller to already hold the worktree lock; nothing here
//! ever takes them the other way round, because a process that reads the ledger
//! to decide which worktree lock to take has already inverted the order.

pub mod claim;
pub mod ledger;
pub mod lock;
pub mod probe;

pub use claim::{claim, lookup, prune_only, release, Block, ClaimRequest, ClaimResult};
pub use ledger::{Entry, Ledger, LoadOutcome};
pub use lock::{held_by_live_process, worktree_lock, worktree_lock_key, LockGuard};
pub use probe::{FakeProbe, PortProbe, RealProbe};

/// SPEC §5.3 asks for every lock anomaly to be "logged loudly". Hooks run
/// detached with no terminal, and §6 captures a hook's stderr into the log a
/// human reads after a worktree wedges — so stderr is the loud channel, and the
/// allocator deliberately does not depend on the reporting module for it.
pub(crate) fn loud(msg: impl std::fmt::Display) {
    eprintln!("paddock: {msg}");
}

#[cfg(test)]
pub(crate) mod testsupport {
    //! SPEC §12 is explicit that the allocator tests run against a *real*
    //! filesystem: `mkdir` and `rename` atomicity is precisely what is under
    //! test, and a mock filesystem would only assert that the mock behaves like
    //! the mock.

    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> TempDir {
            // The counter matters: `unique_token` mixes in a millisecond clock,
            // and two directories made in the same tick from the same call site
            // would otherwise collide.
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("paddock-{tag}-{}-{n}", crate::util::unique_token()));
            fs::create_dir_all(&p).expect("creating a temp dir");
            TempDir(p)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        pub fn join(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        /// A subdirectory that exists, for the many cases needing a real
        /// worktree path `canonicalize` can resolve.
        pub fn child_dir(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(&p).expect("creating a temp subdirectory");
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
