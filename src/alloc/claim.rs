//! SPEC §5.5's claim algorithm, plus the lookup and release paths §5.6 needs.
//!
//! Everything here takes the *ledger* lock and nothing else. The caller holds
//! the worktree lock across the whole hook (§5.3), and inverting that order —
//! reading the ledger to decide which worktree lock to take — is the one thing
//! this module must never do.

use std::path::{Path, PathBuf};

use crate::alloc::ledger::{self, Entry, Ledger, LoadOutcome};
use crate::alloc::lock;
use crate::alloc::probe::PortProbe;
use crate::error::Result;
use crate::util;

/// A contiguous, exclusive run of ports. Half-open on the wire (`base` plus
/// `size`), because §5.5 compares *intervals*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub base: u16,
    pub size: u16,
}

impl Block {
    pub fn ports(&self) -> Vec<u16> {
        (u32::from(self.base)..u32::from(self.base) + u32::from(self.size))
            .filter(|p| *p <= u32::from(u16::MAX))
            .map(|p| p as u16)
            .collect()
    }

    pub fn last(&self) -> u16 {
        if self.size == 0 {
            return self.base;
        }
        (u32::from(self.base) + u32::from(self.size) - 1).min(u32::from(u16::MAX)) as u16
    }

    /// Intervals, not bases. One ledger holds entries from every repo on the
    /// machine and `block_size` comes from each repo's own committed
    /// `.paddock.toml`, so a repo with `block_size = 4` landing on base 3104
    /// matches no existing base yet sits inside a neighbour's `[3100, 3110)`.
    pub fn overlaps(&self, other: &Block) -> bool {
        let (a, sa) = (u32::from(self.base), u32::from(self.size));
        let (b, sb) = (u32::from(other.base), u32::from(other.size));
        a < b + sb && b < a + sa
    }
}

#[derive(Debug, Clone)]
pub struct ClaimRequest {
    /// The path exactly as Herdr reported it.
    pub worktree_as_seen: PathBuf,
    /// Resolved by the *caller*, because `removed` events arrive with the
    /// directory already gone and only the caller knows which fallback applied
    /// (§5.1). When `canonicalize` fails this is the lexically-normalized
    /// as-seen path.
    pub canonical: PathBuf,
    pub id: String,
    pub block_size: u16,
    pub range_start: u16,
    pub range_end: u16,
    pub repo_key: String,
    pub repo_root: String,
    pub branch: String,
}

#[derive(Debug, Clone)]
pub struct ClaimResult {
    pub block: Block,
    /// True only when a block was already recorded and a *different* one came
    /// back — §5.7's signal to run the `reopen` hook.
    pub reallocated: bool,
    /// Whatever was recorded before this claim, reallocated or not.
    pub previous: Option<Block>,
    /// The spelling now recorded in this worktree's entry. §5.5's fast path
    /// hands a recorded block back without rewriting anything, so it is not
    /// necessarily the one this request carried — and §5.6's staged teardown,
    /// which a removal reaches through the entry, has to be keyed on the
    /// entry's or the removal reads a directory nothing ever wrote.
    pub path_as_seen: PathBuf,
    pub pruned: Vec<String>,
    pub load: LoadOutcome,
}

pub fn claim<P: PortProbe>(state_dir: &Path, req: &ClaimRequest, probe: &P) -> Result<ClaimResult> {
    if req.block_size == 0 {
        crate::bail!("block_size must be at least 1");
    }
    if req.range_start > req.range_end {
        crate::bail!("port range {}-{} is empty", req.range_start, req.range_end);
    }

    let path = ledger::ledger_path(state_dir);
    let _guard = lock::ledger_lock(state_dir)?;

    let (mut led, load) = Ledger::load(&path)?;
    let pruned = led.prune(state_dir);

    let found = led
        .find(&req.canonical, &req.worktree_as_seen)
        .map(|(k, e)| (k.clone(), e.clone()));
    let previous = found.as_ref().map(|(_, e)| Block {
        base: e.base,
        size: e.size,
    });

    // The fast path, and the common case: the recorded block is still the right
    // shape, still inside the configured range, and still free.
    if let Some((key, e)) = &found {
        let block = Block {
            base: e.base,
            size: e.size,
        };
        // `in_range` is not redundant: `range` lives in a committed file the repo
        // can edit between one open and the next.
        if e.size == req.block_size
            && within(block, req.range_start, req.range_end)
            && block_is_free(block, probe)
        {
            // An entry from a paddock predating `path_as_seen` names no
            // spelling, and §5.6's staged copy is then keyed on whichever one
            // this event arrived with while §5.1's lookup still finds the entry
            // by its canonical key — the removal reports that no teardown was
            // declared when one was, and the `0600` copy holding the resolved
            // `[env]` is left with nothing that will run or delete it. Writing
            // the spelling closes that for the entry's whole remaining life,
            // and this is the one moment it can be written honestly: the
            // checkout exists, the event names it, and the ledger lock is
            // already held. Leaving the field blank and documenting the gap
            // costs a secret per legacy worktree.
            //
            // It is the only entry this path rewrites, and deliberately so:
            // §5.6 hangs on the fast path keeping an entry's first claim's
            // spelling for every open that follows, so the staged copy stays
            // where the last one put it. A blank field is not a spelling to
            // keep, so filling it takes nothing away, and what is written is the
            // spelling the caller would key on regardless — this open behaves
            // identically, and only the removal that follows can tell. A
            // non-empty field is never touched, however this event spells the
            // path, and a repaired one never comes back here.
            //
            // **What this does not reach is a blank entry whose next event is
            // its own `removed`**, and no keying rule reaches that one either.
            // [`Ledger::find`] answers for a blank entry through its canonical
            // key alone — the other two readings compare against the blank field
            // and against that same key — so the spelling such a removal keys
            // §5.6's copy on *is* the key, and there is no second spelling left
            // to try. The copy is wherever the last open put it, which is the
            // spelling that event carried and which nothing surviving records.
            // It is the same gap [`crate::launcher::sweep_teardowns`] documents
            // for a removal under an unrecorded spelling, and the same reading
            // collects it: `PADDOCK_WORKTREE` names the canonical path, so once
            // the block is released the copy belongs to no worktree the ledger
            // records and the next removal on the machine takes it.
            let mut repaired = false;
            if e.path_as_seen.is_empty() && !req.worktree_as_seen.as_os_str().is_empty() {
                if let Some(slot) = led.blocks.get_mut(key.as_str()) {
                    slot.path_as_seen = req.worktree_as_seen.to_string_lossy().into_owned();
                    repaired = true;
                }
            }
            if !pruned.is_empty() || repaired {
                led.save(&path)?;
            }
            return Ok(ClaimResult {
                block,
                reallocated: false,
                previous,
                path_as_seen: ledger::recorded_as_seen(&e.path_as_seen, &req.worktree_as_seen)
                    .to_path_buf(),
                pruned,
                load,
            });
        }
        crate::alloc::loud(format!(
            "reallocating {}: block {}-{} is no longer usable",
            req.worktree_as_seen.display(),
            block.base,
            block.last()
        ));
    }

    let others: Vec<Block> = led
        .blocks
        .iter()
        .filter(|(k, _)| Some(k.as_str()) != found.as_ref().map(|(k, _)| k.as_str()))
        .map(|(_, e)| Block {
            base: e.base,
            size: e.size,
        })
        .collect();

    let block = scan(req, &others, probe).ok_or_else(|| {
        crate::err!(
            "no free port block in {}-{}; {} live blocks",
            req.range_start,
            req.range_end,
            led.blocks.len()
        )
    })?;

    let entry = Entry {
        base: block.base,
        size: block.size,
        id: req.id.clone(),
        path_as_seen: req.worktree_as_seen.to_string_lossy().into_owned(),
        repo_key: req.repo_key.clone(),
        repo_root: req.repo_root.clone(),
        branch: req.branch.clone(),
        claimed_at: util::now_iso8601(),
    };

    // Re-key onto the canonical form when the entry was found by §5.1's
    // fallback, so one worktree never accumulates two entries.
    let key = ledger::key_for(&req.canonical);
    if let Some((old_key, _)) = &found {
        if old_key != &key {
            led.blocks.shift_remove(old_key);
        }
    }
    led.blocks.insert(key, entry);
    led.save(&path)?;

    Ok(ClaimResult {
        block,
        reallocated: previous.is_some_and(|p| p != block),
        previous,
        path_as_seen: req.worktree_as_seen.clone(),
        pruned,
        load,
    })
}

/// Read-only, and deliberately lock-free: `paddock.status` and the pane
/// entrypoint ask this on every invocation and never modify anything.
///
/// `Ok(None)` means the ledger was read and holds nothing for this worktree.
/// `Err` means it could not be read at all, and the two are not
/// interchangeable: a caller that hears the second as the first skips the
/// teardown of a worktree whose ports are still bound. Healing the file belongs
/// to [`Ledger::load`] under the ledger lock (§5.3); a lock-free reader can only
/// report.
pub fn lookup(
    state_dir: &Path,
    worktree_as_seen: &Path,
    canonical: &Path,
) -> Result<Option<Entry>> {
    let path = ledger::ledger_path(state_dir);
    let Some(led) = Ledger::load_readonly(&path)? else {
        return Ok(None);
    };
    Ok(led
        .find(canonical, worktree_as_seen)
        .map(|(_, e)| e.clone()))
}

/// SPEC §5.6. The caller runs teardown *first* and calls this afterwards, even
/// when teardown failed: a permanently leaked block is worse than an orphaned
/// container the user can see and kill.
pub fn release(
    state_dir: &Path,
    worktree_as_seen: &Path,
    canonical: &Path,
) -> Result<Option<Entry>> {
    let path = ledger::ledger_path(state_dir);
    let _guard = lock::ledger_lock(state_dir)?;

    let (mut led, _load) = Ledger::load(&path)?;
    let removed = led.remove(canonical, worktree_as_seen);
    if removed.is_some() {
        led.save(&path)?;
    }
    Ok(removed)
}

/// Reclaim blocks whose worktrees vanished outside Herdr, without claiming
/// anything — for `paddock.status` and the startup sweep.
pub fn prune_only(state_dir: &Path) -> Result<Vec<String>> {
    let path = ledger::ledger_path(state_dir);
    let _guard = lock::ledger_lock(state_dir)?;

    let (mut led, _load) = Ledger::load(&path)?;
    let pruned = led.prune(state_dir);
    if !pruned.is_empty() {
        led.save(&path)?;
    }
    Ok(pruned)
}

/// Lowest-free-first, ascending from `range.start` on a `block_size` grid, so
/// allocation is tidy and reproducible under test.
fn scan<P: PortProbe>(req: &ClaimRequest, others: &[Block], probe: &P) -> Option<Block> {
    let step = u32::from(req.block_size);
    let mut base = u32::from(req.range_start);
    while base <= u32::from(req.range_end) {
        let candidate = Block {
            base: base as u16,
            size: req.block_size,
        };
        if base + step - 1 > u32::from(req.range_end) {
            break;
        }
        if !others.iter().any(|o| candidate.overlaps(o)) && block_is_free(candidate, probe) {
            return Some(candidate);
        }
        base += step;
    }
    None
}

fn within(block: Block, start: u16, end: u16) -> bool {
    block.base >= start && u32::from(block.base) + u32::from(block.size) - 1 <= u32::from(end)
}

/// §5.5: probe **every** port in the block, not just the first. `all`
/// short-circuits on the first busy port, which changes nothing about the answer
/// and saves a bind per remaining port.
fn block_is_free<P: PortProbe>(block: Block, probe: &P) -> bool {
    block.ports().into_iter().all(|p| probe.is_free(p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::probe::FakeProbe;
    use crate::alloc::testsupport::TempDir;
    use std::fs;

    fn request(wt: &Path, id: &str) -> ClaimRequest {
        ClaimRequest {
            worktree_as_seen: wt.to_path_buf(),
            canonical: fs::canonicalize(wt).unwrap_or_else(|_| util::lexical_normalize(wt)),
            id: id.to_string(),
            block_size: 10,
            range_start: 3100,
            range_end: 3199,
            repo_key: "/repo/.git".into(),
            repo_root: "/repo".into(),
            branch: "main".into(),
        }
    }

    #[test]
    fn block_arithmetic_compares_intervals_not_bases() {
        let a = Block {
            base: 3100,
            size: 10,
        };
        let b = Block {
            base: 3104,
            size: 4,
        };
        assert!(
            a.overlaps(&b) && b.overlaps(&a),
            "3104 sits inside [3100,3110)"
        );
        assert!(!a.overlaps(&Block {
            base: 3110,
            size: 4
        }));
        assert!(!Block {
            base: 3110,
            size: 4
        }
        .overlaps(&a));
        assert_eq!(a.last(), 3109);
        assert_eq!(a.ports().len(), 10);
        assert_eq!(a.ports()[0], 3100);
        assert_eq!(*a.ports().last().unwrap(), 3109);
    }

    #[test]
    fn the_first_claim_takes_the_bottom_of_the_range_and_the_second_is_a_fast_path() {
        let td = TempDir::new("claim-fast");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let probe = FakeProbe::all_free();

        let first = claim(&state, &request(&wt, "a"), &probe).unwrap();
        assert_eq!(
            first.block,
            Block {
                base: 3100,
                size: 10
            }
        );
        assert!(!first.reallocated);
        assert_eq!(first.previous, None);
        assert_eq!(first.load, LoadOutcome::Fresh);

        let second = claim(&state, &request(&wt, "a"), &probe).unwrap();
        assert_eq!(second.block, first.block);
        assert!(!second.reallocated);
        assert_eq!(second.previous, Some(first.block));
        assert_eq!(second.load, LoadOutcome::Loaded);
    }

    #[test]
    fn a_stolen_block_is_reallocated() {
        let td = TempDir::new("claim-stolen");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let probe = FakeProbe::all_free();

        let first = claim(&state, &request(&wt, "a"), &probe).unwrap();
        assert_eq!(first.block.base, 3100);

        // Something outside Herdr took one port of the block while it was closed.
        probe.set_busy(3105);
        let again = claim(&state, &request(&wt, "a"), &probe).unwrap();
        assert_eq!(
            again.block,
            Block {
                base: 3110,
                size: 10
            }
        );
        assert!(again.reallocated);
        assert_eq!(again.previous, Some(first.block));
    }

    #[test]
    fn a_range_edited_under_a_recorded_block_forces_reallocation() {
        let td = TempDir::new("claim-range");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let probe = FakeProbe::all_free();

        assert_eq!(
            claim(&state, &request(&wt, "a"), &probe)
                .unwrap()
                .block
                .base,
            3100
        );

        let mut moved = request(&wt, "a");
        moved.range_start = 3200;
        moved.range_end = 3299;
        let after = claim(&state, &moved, &probe).unwrap();
        assert_eq!(
            after.block,
            Block {
                base: 3200,
                size: 10
            }
        );
        assert!(after.reallocated);
    }

    /// §5.5's overlap rule, which is the whole reason it compares intervals: a
    /// base-only comparison would hand out 3104, four ports inside a neighbour.
    #[test]
    fn a_smaller_block_may_not_land_inside_a_larger_one() {
        let td = TempDir::new("claim-overlap");
        let state = td.child_dir("state");
        let big = td.child_dir("wt-big");
        let small = td.child_dir("wt-small");
        let probe = FakeProbe::all_free();

        assert_eq!(
            claim(&state, &request(&big, "big"), &probe)
                .unwrap()
                .block
                .base,
            3100
        );

        let mut r = request(&small, "small");
        r.block_size = 4;
        let got = claim(&state, &r, &probe).unwrap();
        assert_ne!(got.block.base, 3104, "landed inside the neighbour's block");
        assert_eq!(
            got.block,
            Block {
                base: 3112,
                size: 4
            }
        );
    }

    #[test]
    fn an_exhausted_range_names_the_range_and_the_live_block_count() {
        let td = TempDir::new("claim-exhausted");
        let state = td.child_dir("state");
        let a = td.child_dir("wt-a");
        let b = td.child_dir("wt-b");
        let probe = FakeProbe::all_free();

        let mut ra = request(&a, "a");
        ra.range_end = 3109;
        assert_eq!(claim(&state, &ra, &probe).unwrap().block.base, 3100);

        let mut rb = request(&b, "b");
        rb.range_end = 3109;
        let e = claim(&state, &rb, &probe).unwrap_err();
        assert_eq!(
            e.message(),
            "no free port block in 3100-3109; 1 live blocks"
        );
    }

    /// A block whose *last* port is busy must be skipped: an implementation that
    /// probed only `base` would hand out 3100 here.
    #[test]
    fn every_port_in_a_block_is_probed_before_it_is_handed_out() {
        let td = TempDir::new("claim-probe-all");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let probe = FakeProbe::new([3109]);

        let got = claim(&state, &request(&wt, "a"), &probe).unwrap();
        assert_eq!(got.block.base, 3110);
        assert_eq!(
            probe.probed()[..10].to_vec(),
            (3100..=3109).collect::<Vec<u16>>(),
            "the rejected block was not probed to its end"
        );
    }

    #[test]
    fn a_worktree_removed_outside_herdr_is_pruned_on_the_next_claim() {
        let td = TempDir::new("claim-prune");
        let state = td.child_dir("state");
        let a = td.child_dir("wt-a");
        let b = td.child_dir("wt-b");
        let probe = FakeProbe::all_free();

        assert_eq!(
            claim(&state, &request(&a, "a"), &probe).unwrap().block.base,
            3100
        );
        fs::remove_dir_all(&a).unwrap();

        let got = claim(&state, &request(&b, "b"), &probe).unwrap();
        assert_eq!(got.pruned.len(), 1, "{:?}", got.pruned);
        assert_eq!(
            got.block.base, 3100,
            "the pruned block should be handed straight back out"
        );

        // And the pruning was persisted, not merely computed.
        let led = Ledger::load_readonly(&ledger::ledger_path(&state))
            .unwrap()
            .unwrap();
        assert_eq!(led.blocks.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_worktree_keeps_its_block() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = TempDir::new("claim-prune-perm");
        let state = td.child_dir("state");
        let sealed = td.child_dir("sealed");
        let a = sealed.join("wt-a");
        fs::create_dir_all(&a).unwrap();
        let b = td.child_dir("wt-b");
        let probe = FakeProbe::all_free();

        assert_eq!(
            claim(&state, &request(&a, "a"), &probe).unwrap().block.base,
            3100
        );

        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).unwrap();
        let got = claim(&state, &request(&b, "b"), &probe);
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();

        let got = got.unwrap();
        assert!(
            got.pruned.is_empty(),
            "pruned on an error that was not NotFound"
        );
        assert_eq!(got.block.base, 3110, "a live worktree's block was reused");
    }

    #[test]
    fn a_corrupt_ledger_is_quarantined_and_the_claim_still_succeeds() {
        let td = TempDir::new("claim-corrupt");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        fs::write(ledger::ledger_path(&state), b"}{ not json").unwrap();

        let got = claim(&state, &request(&wt, "a"), &FakeProbe::all_free()).unwrap();
        assert_eq!(got.block.base, 3100);
        match got.load {
            LoadOutcome::Quarantined { moved_to, .. } => assert!(moved_to.exists()),
            other => panic!("expected a quarantine, got {other:?}"),
        }
    }

    /// SPEC §5.1's teardown case, and the one §12 singles out: at `removed` the
    /// directory is already gone, so `canonicalize` fails and the caller falls
    /// back to the lexically-normalized path Herdr reported.
    #[cfg(unix)]
    #[test]
    fn release_finds_the_entry_after_the_worktree_directory_is_gone() {
        let td = TempDir::new("claim-teardown");
        let state = td.child_dir("state");
        let real = td.child_dir("real");
        let wt_real = td.child_dir("real/art-902");
        let link = td.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let as_seen = link.join("art-902");

        let created = request(&as_seen, "art902");
        assert_ne!(
            created.canonical, as_seen,
            "the fixture must actually go through a symlink"
        );
        assert_eq!(
            claim(&state, &created, &FakeProbe::all_free())
                .unwrap()
                .block
                .base,
            3100
        );

        fs::remove_dir_all(&wt_real).unwrap();
        assert!(fs::canonicalize(&as_seen).is_err());
        let canonical_at_teardown = util::lexical_normalize(&as_seen);

        let found = lookup(&state, &as_seen, &canonical_at_teardown).unwrap();
        assert_eq!(found.expect("entry via the as-seen fallback").base, 3100);

        let released = release(&state, &as_seen, &canonical_at_teardown).unwrap();
        assert_eq!(released.expect("released entry").base, 3100);
        assert!(lookup(&state, &as_seen, &canonical_at_teardown)
            .unwrap()
            .is_none());
    }

    /// §5.5's fast path returns a recorded block without rewriting the entry, so
    /// the spelling in it stays the one the first claim recorded however the
    /// later request spells the path. §5.6's staged teardown is keyed on that
    /// spelling, and a caller told the wrong one stages a second copy the
    /// removal following the entry will never look at.
    #[cfg(unix)]
    #[test]
    fn a_fast_path_reclaim_keeps_the_spelling_the_first_claim_recorded() {
        let td = TempDir::new("claim-spelling");
        let state = td.child_dir("state");
        let real = td.child_dir("checkouts/wt-a");
        let link = td.join("home-link");
        std::os::unix::fs::symlink(td.join("checkouts"), &link).unwrap();
        let as_seen = link.join("wt-a");
        let resolved = fs::canonicalize(&real).unwrap();
        assert_ne!(
            as_seen, resolved,
            "the fixture must actually go through a symlink"
        );
        let probe = FakeProbe::all_free();

        let first = claim(&state, &request(&as_seen, "a"), &probe).unwrap();
        assert_eq!(first.path_as_seen, as_seen);

        let second = claim(&state, &request(&resolved, "a"), &probe).unwrap();
        assert!(!second.reallocated, "the fixture is not on the fast path");
        assert_eq!(second.block, first.block);
        assert_eq!(
            second.path_as_seen, as_seen,
            "a claim that rewrote nothing reported a spelling the entry does not hold"
        );

        // A claim that *does* write reports what it wrote, since that is the
        // spelling the entry now holds and the removal will follow.
        let third = claim(
            &state,
            &request(&resolved, "a"),
            &FakeProbe::new(first.block.ports()),
        )
        .unwrap();
        assert!(third.reallocated);
        assert_eq!(third.path_as_seen, resolved);
    }

    /// An entry claimed by a paddock predating [`Entry::path_as_seen`] names no
    /// spelling, while §5.1's lookup still finds it by its canonical key. §5.6's
    /// staged copy is then keyed on whichever spelling each event happens to
    /// carry, so a removal that reaches the entry reads a directory no setup
    /// ever wrote: it reports that no teardown was declared, releases the block,
    /// and strands the `0600` copy. The open is where the spelling is knowable.
    #[cfg(unix)]
    #[test]
    fn a_fast_path_reclaim_records_the_spelling_a_legacy_entry_never_stored() {
        let td = TempDir::new("claim-legacy-spelling");
        let state = td.child_dir("state");
        let real = td.child_dir("checkouts/wt-a");
        let link = td.join("home-link");
        std::os::unix::fs::symlink(td.join("checkouts"), &link).unwrap();
        let as_seen = link.join("wt-a");
        let resolved = fs::canonicalize(&real).unwrap();
        assert_ne!(
            as_seen, resolved,
            "the fixture must actually go through a symlink"
        );

        // What a paddock from before the field left behind: keyed canonically,
        // with nothing to say about how Herdr spelled the path.
        let path = ledger::ledger_path(&state);
        let mut led = Ledger::new();
        led.blocks.insert(
            ledger::key_for(&resolved),
            Entry {
                base: 3100,
                size: 10,
                id: "repo_deadbeef".into(),
                path_as_seen: String::new(),
                repo_key: "/repo/.git".into(),
                repo_root: "/repo".into(),
                branch: "main".into(),
                claimed_at: "2026-08-08T11:48:00Z".into(),
            },
        );
        led.save(&path).unwrap();

        let got = claim(&state, &request(&as_seen, "a"), &FakeProbe::all_free()).unwrap();
        assert!(!got.reallocated, "the fixture is not on the fast path");
        assert_eq!(got.block.base, 3100);
        assert_eq!(got.path_as_seen, as_seen);

        let back = Ledger::load_readonly(&path).unwrap().unwrap();
        assert_eq!(
            back.blocks[ledger::key_for(&resolved).as_str()].path_as_seen,
            as_seen.to_string_lossy(),
            "the entry a removal follows still names no spelling"
        );
    }

    #[test]
    fn lookup_and_release_are_quiet_about_worktrees_they_have_never_seen() {
        let td = TempDir::new("claim-unknown");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        assert!(lookup(&state, &wt, &wt).unwrap().is_none());
        assert!(release(&state, &wt, &wt).unwrap().is_none());
        assert!(prune_only(&state).unwrap().is_empty());
        assert!(
            !ledger::ledger_path(&state).exists(),
            "a read of an empty ledger must not create one"
        );
    }

    #[test]
    fn prune_only_reclaims_without_allocating() {
        let td = TempDir::new("claim-prune-only");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        assert_eq!(
            claim(&state, &request(&wt, "a"), &FakeProbe::all_free())
                .unwrap()
                .block
                .base,
            3100
        );
        fs::remove_dir_all(&wt).unwrap();

        let pruned = prune_only(&state).unwrap();
        assert_eq!(pruned.len(), 1);
        let led = Ledger::load_readonly(&ledger::ledger_path(&state))
            .unwrap()
            .unwrap();
        assert!(led.blocks.is_empty());
    }

    #[test]
    fn a_claim_records_everything_the_hook_abi_and_status_need() {
        let td = TempDir::new("claim-entry");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let mut r = request(&wt, "reporting_platform_a3f19c22");
        r.branch = String::new(); // detached HEAD: §10 says proceed
        claim(&state, &r, &FakeProbe::all_free()).unwrap();

        let e = lookup(&state, &wt, &r.canonical).unwrap().unwrap();
        assert_eq!(e.id, "reporting_platform_a3f19c22");
        assert_eq!(e.size, 10);
        assert_eq!(e.repo_key, "/repo/.git");
        assert_eq!(e.repo_root, "/repo");
        assert_eq!(e.branch, "");
        assert_eq!(e.path_as_seen, wt.to_string_lossy());
        assert!(e.claimed_at.ends_with('Z'), "{}", e.claimed_at);
    }

    #[test]
    fn a_degenerate_request_is_rejected_rather_than_looping() {
        let td = TempDir::new("claim-degenerate");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let probe = FakeProbe::all_free();

        let mut zero = request(&wt, "a");
        zero.block_size = 0;
        assert!(claim(&state, &zero, &probe)
            .unwrap_err()
            .message()
            .contains("block_size"));

        let mut inverted = request(&wt, "a");
        inverted.range_start = 3200;
        inverted.range_end = 3100;
        assert!(claim(&state, &inverted, &probe)
            .unwrap_err()
            .message()
            .contains("empty"));
    }

    /// §5.6 runs teardown before the release, and `herdr worktree remove` deletes
    /// the checkout first — so for the length of a teardown the entry looks
    /// exactly like the garbage prune exists to collect. Reclaiming it there
    /// hands the next worktree ports the old teardown is still stopping.
    #[test]
    fn a_block_whose_removal_still_holds_the_worktree_lock_is_not_pruned() {
        let td = TempDir::new("claim-prune-teardown");
        let state = td.child_dir("state");
        let a = td.child_dir("wt-a");
        let b = td.child_dir("wt-b");
        let probe = FakeProbe::all_free();
        assert_eq!(
            claim(&state, &request(&a, "a"), &probe).unwrap().block.base,
            3100
        );

        // Exactly what a removal leaves on disk: the checkout deleted, the
        // worktree lock held by a live process across teardown and release.
        let guard = lock::worktree_lock(&state, &a, 1_000).unwrap();
        fs::remove_dir_all(&a).unwrap();

        let during = claim(&state, &request(&b, "b"), &probe).unwrap();
        assert!(during.pruned.is_empty(), "{:?}", during.pruned);
        assert_eq!(during.block.base, 3110, "3100 was handed out mid-teardown");
        assert!(lookup(&state, &a, &util::lexical_normalize(&a))
            .unwrap()
            .is_some());

        drop(guard); // the removal finished; the entry is ordinary garbage again
        assert_eq!(prune_only(&state).unwrap().len(), 1);
    }

    /// §5.6 runs teardown off this answer, so "unreadable" must not arrive as
    /// "nothing to release".
    #[test]
    fn lookup_refuses_to_answer_from_a_ledger_it_cannot_parse() {
        let td = TempDir::new("claim-unreadable");
        let state = td.child_dir("state");
        let wt = td.child_dir("wt-a");
        let path = ledger::ledger_path(&state);
        fs::write(&path, b"{\"version\": 1, \"blocks\": {\"/wt/a\": ").unwrap();

        let e = lookup(&state, &wt, &wt).unwrap_err();
        assert!(e.message().contains("ports.json"), "{e}");
        assert!(path.exists(), "a lock-free read must not quarantine");
    }
}
