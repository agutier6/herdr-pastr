//! SPEC §12's lock-contention test: real subprocesses, one state directory.
//!
//! Threads will not do. They share a pid, which defeats the liveness check the
//! worktree lock depends on, and they share an address space, which would let a
//! single in-process mutex accidentally provide the mutual exclusion that
//! §5.3's `mkdir` protocol is supposed to provide on its own.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use paddock::alloc::{worktree_lock, worktree_lock_key};

/// The fixed-argv harness from `src/bin/`; the main binary's argv belongs to
/// the entrypoint layer and is deliberately not depended on here.
const PROBE: &str = env!("CARGO_BIN_EXE_paddock-claim-probe");

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> TempRoot {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("paddock-it-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("creating a temp root");
        TempRoot(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// §10: "Concurrent creates → lock serialises; both get distinct,
/// non-overlapping blocks."
#[test]
fn concurrent_processes_get_distinct_non_overlapping_blocks() {
    const N: usize = 6;
    const SIZE: u16 = 4;
    // High enough to be uninteresting to anything else on a dev machine, and
    // wide enough that a few genuinely busy ports change nothing.
    const START: u16 = 41_000;
    const END: u16 = 41_599;

    let root = TempRoot::new("contention");
    let state = root.path().join("state");
    fs::create_dir_all(&state).unwrap();

    // Spawn every child before waiting on any of them: the contention is the
    // point, and waiting in the loop would serialise them for us.
    let children: Vec<_> = (0..N)
        .map(|i| {
            let wt = root.path().join(format!("wt-{i}"));
            fs::create_dir_all(&wt).unwrap();
            Command::new(PROBE)
                .arg(&state)
                .arg(&wt)
                .arg(SIZE.to_string())
                .arg(START.to_string())
                .arg(END.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawning the claim probe")
        })
        .collect();

    let mut blocks: Vec<(u32, u32)> = Vec::new();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "a claim failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = text.split_whitespace();
        let base: u32 = fields.next().expect("base").parse().expect("numeric base");
        let size: u32 = fields.next().expect("size").parse().expect("numeric size");
        assert_eq!(size, u32::from(SIZE));
        blocks.push((base, size));
    }

    assert_eq!(blocks.len(), N);
    for i in 0..blocks.len() {
        for j in (i + 1)..blocks.len() {
            let (a, sa) = blocks[i];
            let (b, sb) = blocks[j];
            assert_ne!(a, b, "two processes were handed the same base {a}");
            assert!(
                a + sa <= b || b + sb <= a,
                "blocks overlap: [{a},{}) and [{b},{})",
                a + sa,
                b + sb
            );
        }
    }
}

/// §12, and the reason §5.3 keys the worktree lock lexically: a `removed` event
/// fired with the directory already deleted must derive the *same* `wt.<key>` as
/// its `created` did. A key derived from `PADDOCK_ID` fails this, because
/// `PADDOCK_ID` needs `fs::canonicalize` and `canonicalize` needs the path.
#[test]
#[cfg(unix)]
fn a_removed_event_derives_the_same_lock_key_as_its_created_did() {
    let root = TempRoot::new("lockkey");
    let state = root.path().join("state");
    let real = root.path().join("checkouts");
    let worktree = real.join("feature-a");
    fs::create_dir_all(&worktree).unwrap();

    // Herdr reports the path it knows, which may reach the worktree through a
    // symlinked home directory — precisely when canonical and as-seen diverge.
    let link = root.path().join("home-link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let as_seen = link.join("feature-a");

    let at_created = worktree_lock_key(&as_seen);
    assert_ne!(
        fs::canonicalize(&as_seen).unwrap(),
        as_seen,
        "the fixture must actually go through a symlink"
    );

    // `worktree.created`: the lock lives where the key says it does.
    let guard = worktree_lock(&state, &as_seen, 1_000).unwrap();
    let expected = state.join(format!("wt.{at_created}.lock.d"));
    assert_eq!(guard.path(), expected);
    assert!(expected.exists());
    drop(guard);
    assert!(!expected.exists(), "the lock directory outlived its guard");

    // `worktree.removed`, with the directory already gone.
    fs::remove_dir_all(&real).unwrap();
    assert!(
        fs::canonicalize(&as_seen).is_err(),
        "the fixture must actually delete the worktree"
    );

    let at_removed = worktree_lock_key(&as_seen);
    assert_eq!(
        at_created, at_removed,
        "teardown derived a different lock key and would have run with no mutual exclusion"
    );

    let guard = worktree_lock(&state, &as_seen, 1_000).unwrap();
    assert_eq!(guard.path(), expected);
    drop(guard);
}

/// The lexical transform is the whole mechanism, so pin its shape.
#[test]
fn the_lock_key_is_a_stable_lexical_digest() {
    let key = worktree_lock_key(Path::new("/Users/you/.herdr/worktrees/feature-a"));
    assert_eq!(key.len(), 16);
    assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        key,
        worktree_lock_key(Path::new("/Users/you/.herdr/worktrees/./feature-a/"))
    );
    assert_ne!(
        key,
        worktree_lock_key(Path::new("/Users/you/.herdr/worktrees/feature-b"))
    );
}
