//! `$HERDR_PLUGIN_STATE_DIR/ports.json` — SPEC §5.2.
//!
//! One file holds every worktree on the machine, from every repo, which is why
//! §5.5 compares intervals rather than bases: `block_size` comes from each
//! repo's own committed `.paddock.toml`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::alloc::lock;
use crate::error::{Context as _, Error, Result};
use crate::util;

/// The only format this paddock understands. Anything else is a hard error
/// rather than a guess (§5.5).
pub const VERSION: u32 = 1;

/// The ledger's filename inside the state directory.
pub const FILE_NAME: &str = "ports.json";

pub fn ledger_path(state_dir: &Path) -> PathBuf {
    state_dir.join(FILE_NAME)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub base: u16,
    pub size: u16,
    /// SPEC §5.1's stable identity. Recorded so `paddock.status` and teardown can
    /// report it without re-deriving; never used as a lookup key.
    #[serde(default)]
    pub id: String,
    /// The path exactly as Herdr reported it. §5.1's teardown fallback matches
    /// against this when `canonicalize` fails because the directory is gone.
    #[serde(default)]
    pub path_as_seen: String,
    #[serde(default)]
    pub repo_key: String,
    #[serde(default)]
    pub repo_root: String,
    /// Display only — §5.2 is explicit that nothing may key logic on it, since
    /// a detached HEAD has no branch at all.
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub claimed_at: String,
}

/// Keyed by the canonical worktree path when one could be resolved, and by the
/// lexically-normalized as-seen path otherwise. [`Ledger::find`] matches either.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Ledger {
    pub version: u32,
    #[serde(default)]
    pub blocks: IndexMap<String, Entry>,
}

impl Default for Ledger {
    fn default() -> Self {
        Ledger {
            version: VERSION,
            blocks: IndexMap::new(),
        }
    }
}

/// What [`Ledger::load`] had to do to produce the ledger it returned. The caller
/// reports `Quarantined` to the user (§10) rather than swallowing it.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadOutcome {
    /// No ledger yet — the first worktree on this machine.
    Fresh,
    Loaded,
    Quarantined {
        moved_to: PathBuf,
        reason: String,
    },
}

/// Only the version, parsed first and on its own. A ledger from the future must
/// produce §5.5's hard error, not a quarantine — quarantining would discard data
/// written by a paddock that understood it.
#[derive(Deserialize)]
struct VersionProbe {
    version: Option<u32>,
}

impl Ledger {
    pub fn new() -> Ledger {
        Ledger::default()
    }

    pub fn load(path: &Path) -> Result<(Ledger, LoadOutcome)> {
        let raw = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok((Ledger::new(), LoadOutcome::Fresh))
            }
            // Not "unparseable" — the file may be perfectly good and merely
            // unreadable, and starting from empty would hand out ports that
            // other worktrees hold. Fail loudly instead.
            Err(e) => {
                return Err(Error::from(e).context(format!("reading {}", path.display())));
            }
        };

        match serde_json::from_slice::<VersionProbe>(&raw) {
            Ok(VersionProbe { version: Some(v) }) if v != VERSION => {
                crate::bail!(
                    "{} declares version {v} but this paddock understands only version {VERSION}; \
                     refusing to guess at a newer format — upgrade paddock, or move the file aside \
                     by hand if it is stale",
                    path.display()
                );
            }
            Ok(VersionProbe { version: Some(_) }) => {}
            Ok(VersionProbe { version: None }) => {
                return quarantine(path, "no `version` field");
            }
            Err(e) => return quarantine(path, &format!("not valid JSON: {e}")),
        }

        match serde_json::from_slice::<Ledger>(&raw) {
            Ok(ledger) => Ok((ledger, LoadOutcome::Loaded)),
            Err(e) => quarantine(path, &format!("version 1 but unreadable: {e}")),
        }
    }

    /// A read-only load for callers with no lock: `lookup` and `paddock.status`.
    ///
    /// It deliberately does *not* quarantine. Renaming the file without holding
    /// the ledger lock races a concurrent `claim`, and the loser of that race
    /// would carry a freshly written, perfectly good ledger off to
    /// `ports.json.corrupt.*`. What it can do instead of healing is refuse to
    /// answer: a ledger nobody can parse means "unknown", never "no entry", and
    /// the difference is whether a `removed` runs the teardown staged for a
    /// worktree that still holds ten ports or exits 0 believing it has nothing
    /// to tear down. Healing belongs to [`Ledger::load`] under the ledger lock.
    pub fn load_readonly(path: &Path) -> Result<Option<Ledger>> {
        let raw = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::from(e).context(format!("reading {}", path.display()))),
        };
        if let Ok(VersionProbe { version: Some(v) }) = serde_json::from_slice::<VersionProbe>(&raw)
        {
            if v != VERSION {
                crate::bail!(
                    "{} declares version {v} but this paddock understands only version {VERSION}",
                    path.display()
                );
            }
        }
        match serde_json::from_slice::<Ledger>(&raw) {
            Ok(led) => Ok(Some(led)),
            Err(e) => crate::bail!(
                "{} could not be read ({e}); the next worktree paddock opens quarantines it and \
                 rebuilds from empty — or move it aside by hand",
                path.display()
            ),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        // Temp file beside it, fsync, rename — §5.3's rule against leaving
        // truncated JSON behind a crash. `util::write_atomic` is that recipe.
        util::write_atomic(path, &bytes, None).ctx(format!("writing {}", path.display()))
    }

    /// SPEC §5.1: try the canonical form, then fall back to matching a
    /// lexically-normalized original. The fallback is what makes teardown work
    /// once the directory is gone and `canonicalize` can no longer answer.
    pub fn find(&self, canonical: &Path, as_seen: &Path) -> Option<(&String, &Entry)> {
        if let Some(kv) = self.blocks.get_key_value(key_for(canonical).as_str()) {
            return Some(kv);
        }
        let want = util::lexical_normalize(as_seen);
        self.blocks.iter().find(|(k, e)| {
            util::lexical_normalize(Path::new(e.path_as_seen.as_str())) == want
                // Also match the key itself: an entry claimed while the
                // directory was unresolvable is keyed by the normalized as-seen
                // path, and a later lookup that *can* canonicalize would
                // otherwise miss it.
                || util::lexical_normalize(Path::new(k.as_str())) == want
        })
    }

    pub fn remove(&mut self, canonical: &Path, as_seen: &Path) -> Option<Entry> {
        let key = self.find(canonical, as_seen).map(|(k, _)| k.clone())?;
        // `shift_remove`, not `swap_remove`: allocation order is what makes the
        // file readable and the tests reproducible.
        self.blocks.shift_remove(&key)
    }

    /// Drop entries whose worktree is gone, for the `git worktree remove` in a
    /// plain shell that never fires `worktree.removed` (§5.5).
    ///
    /// Only `NotFound` counts. An existence check would report false for
    /// permission errors, I/O errors, and unmounted network paths alike, and
    /// pruning on any of those silently releases a live worktree's block.
    ///
    /// A missing directory is not sufficient on its own either. `herdr worktree
    /// remove` deletes the checkout before the event fires, so an entry reads as
    /// garbage for the whole length of its own teardown (§5.6); an entry whose
    /// worktree lock is still held is left for the process holding it. That is a
    /// `stat` of the lock directory and never an acquisition, so §5.3's
    /// worktree-lock-first ordering is intact even though this runs under the
    /// ledger lock.
    ///
    /// **Both spellings the entry knows are asked about**, because the two
    /// keyings of §5.3's lock are not the same string. A lifecycle event keys it
    /// on the path *that event* reported — §5.3 requires a purely lexical
    /// transform, so `created` and `removed` derive one key without a filesystem
    /// that can no longer answer — while everything reached through the entry
    /// keys on the spelling the entry recorded. §5.1's two spellings diverge
    /// through a symlink, and a `removed` reported under the resolved name then
    /// holds `wt.<digest of the key>.lock.d` while `path_as_seen` still names
    /// the symlinked one: asking about the recorded spelling alone finds that
    /// lock free and hands the block to the next worktree while the staged
    /// teardown is still stopping the services bound to those ports.
    ///
    /// The pair is everything the entry can name, and §5.3's ban on deriving a
    /// lock key from the ledger is why there is nothing else to ask. It costs
    /// this nothing for a removal: one reported under a third spelling misses
    /// the canonical key and the recorded path alike, so [`Ledger::find`] cannot
    /// reach the entry either — that removal runs no teardown and releases
    /// nothing, and what it leaves behind is exactly the garbage collected here.
    /// The one lock neither question sees belongs to a hook running under a
    /// spelling nothing recorded, whose own checkout was deleted beneath it
    /// while it ran; a reading of the entry cannot reach that by construction.
    pub fn prune(&mut self, state_dir: &Path) -> Vec<String> {
        let gone: Vec<String> = self
            .blocks
            .iter()
            .filter(|(k, _)| {
                matches!(fs::symlink_metadata(Path::new(k.as_str())),
                         Err(e) if e.kind() == ErrorKind::NotFound)
            })
            .filter(|(k, e)| {
                let key = Path::new(k.as_str());
                // An entry written by a paddock old enough to lack
                // `path_as_seen` falls back to the key, which then makes the
                // second question the same as the first — one wasted `stat` on
                // an entry that already pays one per prune.
                let recorded = recorded_as_seen(&e.path_as_seen, key);
                !lock::worktree_is_busy(state_dir, recorded)
                    && !lock::worktree_is_busy(state_dir, key)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in &gone {
            self.blocks.shift_remove(k);
        }
        gone
    }
}

/// The ledger key for a path. Normalized lexically so a trailing slash or an
/// embedded `.` cannot produce a second entry for one worktree.
pub fn key_for(path: &Path) -> String {
    util::lexical_normalize(path).to_string_lossy().into_owned()
}

/// The spelling to key on for a worktree the ledger already knows: the one
/// `created` reported, and the caller's own only when no entry names one.
///
/// §5.1's two paths are one path spelled two ways, and they diverge through a
/// symlink — a symlinked home, macOS's `/tmp`. Everything §5.3 and §5.6 hang off
/// the path hangs off the *as-seen* half, so a reader that keys on whichever
/// spelling reached it asks about a lock nobody holds, or reads a directory no
/// setup ever wrote. An entry from a paddock predating [`Entry::path_as_seen`]
/// carries an empty one, and [`crate::util::lexical_normalize`] answers `.` for
/// that, which would gather every such worktree under a single digest.
pub fn recorded_as_seen<'a>(recorded: &'a str, fallback: &'a Path) -> &'a Path {
    if recorded.is_empty() {
        fallback
    } else {
        Path::new(recorded)
    }
}

/// SPEC §5.5: rename to `ports.json.corrupt.<ts>` and continue from empty.
/// Failing hard would wedge every worktree on the machine until a human deleted
/// the file, and recovering from empty is safe precisely because `claim` probes.
fn quarantine(path: &Path, reason: &str) -> Result<(Ledger, LoadOutcome)> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| FILE_NAME.to_string());

    let stamp = util::compact_stamp(util::unix_secs());
    let mut target = dir.join(format!("{stem}.corrupt.{stamp}"));
    if target.exists() {
        // Two corruptions inside one second is unlikely but must not silently
        // overwrite the first quarantined copy.
        target = dir.join(format!("{stem}.corrupt.{stamp}-{}", util::unique_token()));
    }

    fs::rename(path, &target).ctx(format!(
        "quarantining {} to {}",
        path.display(),
        target.display()
    ))?;
    crate::alloc::loud(format!(
        "{} was {reason}; moved to {} and rebuilding from empty",
        path.display(),
        target.display()
    ));

    Ok((
        Ledger::new(),
        LoadOutcome::Quarantined {
            moved_to: target,
            reason: reason.to_string(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::testsupport::TempDir;

    fn entry(base: u16, size: u16, as_seen: &str) -> Entry {
        Entry {
            base,
            size,
            id: "repo_deadbeef".into(),
            path_as_seen: as_seen.into(),
            repo_key: "/repo/.git".into(),
            repo_root: "/repo".into(),
            branch: "main".into(),
            claimed_at: "2026-08-08T11:48:00Z".into(),
        }
    }

    #[test]
    fn a_missing_ledger_loads_fresh_and_writes_nothing() {
        let td = TempDir::new("ledger-fresh");
        let p = ledger_path(td.path());
        let (l, outcome) = Ledger::load(&p).unwrap();
        assert_eq!(outcome, LoadOutcome::Fresh);
        assert!(l.blocks.is_empty());
        assert_eq!(l.version, VERSION);
        assert!(!p.exists(), "load must not create the file");
    }

    #[test]
    fn save_then_load_round_trips_and_leaves_no_temp_files() {
        let td = TempDir::new("ledger-roundtrip");
        let p = ledger_path(td.path());
        let mut l = Ledger::new();
        l.blocks.insert("/wt/a".into(), entry(3100, 10, "/wt/a"));
        l.blocks.insert("/wt/b".into(), entry(3110, 10, "/wt/b"));
        l.save(&p).unwrap();

        let (back, outcome) = Ledger::load(&p).unwrap();
        assert_eq!(outcome, LoadOutcome::Loaded);
        assert_eq!(back, l);
        assert_eq!(
            back.blocks.keys().collect::<Vec<_>>(),
            vec!["/wt/a", "/wt/b"],
            "insertion order is the file's reading order"
        );

        let names: Vec<String> = fs::read_dir(td.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![FILE_NAME.to_string()]);
    }

    #[test]
    fn a_version_from_the_future_is_a_hard_error() {
        let td = TempDir::new("ledger-version");
        let p = ledger_path(td.path());
        fs::write(&p, br#"{"version": 2, "blocks": {}}"#).unwrap();
        let e = Ledger::load(&p).unwrap_err();
        assert!(e.message().contains("version 2"), "{e}");
        assert!(p.exists(), "a future ledger must not be quarantined away");
    }

    #[test]
    fn a_corrupt_ledger_is_quarantined_and_rebuilds_from_empty() {
        let td = TempDir::new("ledger-corrupt");
        let p = ledger_path(td.path());
        fs::write(&p, b"{\"version\": 1, \"blocks\": {\"/wt/a\": ").unwrap();

        let (l, outcome) = Ledger::load(&p).unwrap();
        assert!(l.blocks.is_empty());
        let LoadOutcome::Quarantined { moved_to, reason } = outcome else {
            panic!("expected a quarantine");
        };
        assert!(moved_to.exists(), "the corrupt bytes must be kept");
        assert!(!p.exists(), "the corrupt file must be moved out of the way");
        assert!(
            moved_to
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ports.json.corrupt."),
            "{moved_to:?}"
        );
        assert!(reason.contains("valid JSON"), "{reason}");
    }

    #[test]
    fn a_ledger_without_a_version_is_treated_as_corrupt() {
        let td = TempDir::new("ledger-noversion");
        let p = ledger_path(td.path());
        fs::write(&p, br#"{"blocks": {}}"#).unwrap();
        let (_, outcome) = Ledger::load(&p).unwrap();
        assert!(matches!(outcome, LoadOutcome::Quarantined { .. }));
    }

    /// A crash mid-write leaves the sibling temp file behind; §5.3's
    /// write-temp-then-rename means the ledger itself is never the truncated
    /// one, so recovery is simply that the leftover is ignored.
    #[test]
    fn a_leftover_temp_file_from_a_torn_write_is_ignored() {
        let td = TempDir::new("ledger-torn");
        let p = ledger_path(td.path());
        let mut l = Ledger::new();
        l.blocks.insert("/wt/a".into(), entry(3100, 10, "/wt/a"));
        l.save(&p).unwrap();

        fs::write(
            td.join(".ports.json.tmp.999.123"),
            b"{\"version\": 1, \"bloc",
        )
        .unwrap();

        let (back, outcome) = Ledger::load(&p).unwrap();
        assert_eq!(outcome, LoadOutcome::Loaded);
        assert_eq!(back.blocks.len(), 1);
        assert_eq!(back.blocks["/wt/a"].base, 3100);
    }

    #[test]
    fn find_prefers_the_canonical_key_and_falls_back_to_the_path_as_seen() {
        let mut l = Ledger::new();
        l.blocks
            .insert("/private/var/wt/a".into(), entry(3100, 10, "/var/wt/a"));

        let (k, e) = l
            .find(Path::new("/private/var/wt/a"), Path::new("/var/wt/a"))
            .expect("canonical hit");
        assert_eq!(k, "/private/var/wt/a");
        assert_eq!(e.base, 3100);

        // Teardown: `canonicalize` failed, so the caller passes the normalized
        // as-seen path as both arguments.
        let (_, e) = l
            .find(Path::new("/var/wt/a"), Path::new("/var/./wt/a/"))
            .expect("as-seen fallback");
        assert_eq!(e.base, 3100);

        assert!(l
            .find(Path::new("/var/wt/b"), Path::new("/var/wt/b"))
            .is_none());
    }

    #[test]
    fn find_matches_a_normalized_key_when_the_entry_was_claimed_unresolved() {
        let mut l = Ledger::new();
        l.blocks
            .insert("/var/wt/a".into(), entry(3100, 10, "/var/wt/a"));
        let (_, e) = l
            .find(Path::new("/somewhere/else"), Path::new("/var/wt/a"))
            .expect("normalized-key fallback");
        assert_eq!(e.base, 3100);
    }

    #[test]
    fn remove_returns_the_entry_and_keeps_the_rest_in_order() {
        let mut l = Ledger::new();
        l.blocks.insert("/wt/a".into(), entry(3100, 10, "/wt/a"));
        l.blocks.insert("/wt/b".into(), entry(3110, 10, "/wt/b"));
        l.blocks.insert("/wt/c".into(), entry(3120, 10, "/wt/c"));

        let gone = l.remove(Path::new("/wt/b"), Path::new("/wt/b")).unwrap();
        assert_eq!(gone.base, 3110);
        assert_eq!(l.blocks.keys().collect::<Vec<_>>(), vec!["/wt/a", "/wt/c"]);
        assert!(l.remove(Path::new("/wt/b"), Path::new("/wt/b")).is_none());
    }

    #[test]
    fn prune_drops_a_missing_path_and_keeps_a_live_one() {
        let td = TempDir::new("ledger-prune");
        let live = td.child_dir("live");
        let dead = td.join("dead");

        let mut l = Ledger::new();
        l.blocks.insert(
            live.to_string_lossy().into_owned(),
            entry(3100, 10, &live.to_string_lossy()),
        );
        l.blocks.insert(
            dead.to_string_lossy().into_owned(),
            entry(3110, 10, &dead.to_string_lossy()),
        );

        let pruned = l.prune(td.path());
        assert_eq!(pruned, vec![dead.to_string_lossy().into_owned()]);
        assert_eq!(l.blocks.len(), 1);
        assert!(l.blocks.contains_key(&live.to_string_lossy().into_owned()));
    }

    /// A removal takes §5.3's lock on the path *its own event* reported, which
    /// through a symlink is the resolved spelling while the entry still records
    /// the symlinked one it was claimed with. §10's row — "teardown still
    /// running when a claim prunes → the entry's worktree lock is held, so
    /// prune leaves it" — has to hold for that reading of the path too, or the
    /// next claim is handed ports a `docker compose down -v` is still unwinding.
    #[test]
    fn prune_leaves_an_entry_whose_removal_locked_on_the_canonical_spelling() {
        let td = TempDir::new("ledger-prune-keying");
        // Neither path exists: `herdr worktree remove` deletes the checkout
        // before it fires the event, which is what makes this entry a candidate.
        let key = td.join("checkouts/wt-a");
        let symlinked = td.join("home-link/wt-a");

        let mut l = Ledger::new();
        l.blocks.insert(
            key.to_string_lossy().into_owned(),
            entry(3100, 10, &symlinked.to_string_lossy()),
        );

        let guard = lock::worktree_lock(td.path(), &key, 1_000).unwrap();
        assert!(
            l.prune(td.path()).is_empty(),
            "reclaimed a block while its teardown was running under the lock"
        );
        assert_eq!(l.blocks.len(), 1);

        // The lock is the only thing that kept it: the removal finished, so the
        // entry is ordinary garbage.
        drop(guard);
        assert_eq!(l.prune(td.path()).len(), 1);
        assert!(l.blocks.is_empty());
    }

    /// §10: "Worktree path unreadable but not missing → keep the entry."
    #[cfg(unix)]
    #[test]
    fn prune_refuses_to_drop_an_unreadable_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = TempDir::new("ledger-prune-perm");
        let parent = td.child_dir("sealed");
        let wt = parent.join("wt");
        fs::create_dir_all(&wt).unwrap();

        let key = wt.to_string_lossy().into_owned();
        let mut l = Ledger::new();
        l.blocks.insert(key.clone(), entry(3100, 10, &key));

        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        let pruned = l.prune(td.path());
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();

        // Running as root defeats the permission bits, and then the path is
        // simply readable and present — the entry survives either way, which is
        // the property under test.
        assert!(
            pruned.is_empty(),
            "pruned on an error that was not NotFound"
        );
        assert_eq!(l.blocks.len(), 1);
    }

    #[test]
    fn load_readonly_refuses_a_corrupt_ledger_without_quarantining_it() {
        let td = TempDir::new("ledger-ro");
        let p = ledger_path(td.path());
        assert!(Ledger::load_readonly(&p).unwrap().is_none());

        fs::write(&p, b"nonsense").unwrap();
        let e = Ledger::load_readonly(&p).unwrap_err();
        assert!(e.message().contains("could not be read"), "{e}");
        assert!(p.exists(), "a read-only load must not quarantine");

        let mut l = Ledger::new();
        l.blocks.insert("/wt/a".into(), entry(3100, 10, "/wt/a"));
        l.save(&p).unwrap();
        assert_eq!(Ledger::load_readonly(&p).unwrap().unwrap(), l);
    }

    /// The spelling a reader keys on has to be the entry's, since that is the
    /// one `created` staged and locked under; its own is a guess that happens to
    /// be right only while Herdr reports one spelling. The empty case is the
    /// reason the rule is a function at all: `lexical_normalize("")` is `.`, one
    /// digest for every worktree claimed by a paddock predating the field.
    #[test]
    fn a_recorded_spelling_is_preferred_and_an_empty_one_never_keys_on_a_dot() {
        let fallback = Path::new("/private/var/wt/a");
        assert_eq!(
            recorded_as_seen("/var/wt/a", fallback),
            Path::new("/var/wt/a")
        );
        assert_eq!(recorded_as_seen("", fallback), fallback);
        assert_eq!(util::lexical_normalize(Path::new("")), PathBuf::from("."));
    }

    #[test]
    fn key_for_normalizes_without_touching_the_filesystem() {
        assert_eq!(key_for(Path::new("/a/b/")), "/a/b");
        assert_eq!(key_for(Path::new("/a/./c/../b")), "/a/b");
    }
}
