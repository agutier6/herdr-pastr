//! Two locks at two scopes, and the break dance between them — SPEC §5.3.
//!
//! Both are an atomic `mkdir` of a directory: portable, works on macOS without
//! `flock`, and self-evidently atomic. Both record the holder's pid, an ISO
//! timestamp, and a unique token in an `owner.json` inside.
//!
//! |                  | ledger lock           | worktree lock                                        |
//! |------------------|-----------------------|------------------------------------------------------|
//! | path             | `$STATE/ports.lock.d` | `$STATE/wt.<key>.lock.d`                             |
//! | held across      | one read-modify-write | the entire hook                                      |
//! | duration         | milliseconds          | up to `timeout_ms` (default 15 m)                    |
//! | stale when       | 60 s old              | the holder pid is dead, or that holder has gone a day without a word |
//! | …if it names nobody | 60 s old           | `timeout_ms` + margin; 60 s for a caller with no hook to size that with |
//!
//! The 60-second rule must never reach a worktree lock that names a holder: a
//! legitimate setup hook bringing up a Docker stack for four minutes would have
//! its lock broken out from under it. `kill(pid, 0)` decides those, and the day
//! bounds the holder's *silence* — a worktree holder touches its own directory
//! every [`HOLDER_HEARTBEAT`] while it works — because a lock's wall-clock age
//! says nothing about the process inside it: §4.6 puts no ceiling on
//! `timeout_ms`, and a suspended laptop carries `SystemTime` across the sleep
//! while the `Instant` deadline that kills the hook stands still.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::alloc::loud;
use crate::error::{Context as _, Result};
use crate::util;

const OWNER_FILE: &str = "owner.json";

/// The ledger lock's name; its directory is `ports.lock.d` beside `ports.json`.
pub const LEDGER_LOCK_NAME: &str = "ports";

/// SPEC §5.3's 60 s, for the ledger lock and for the break lock alike.
pub const STALE_AFTER: Duration = Duration::from_secs(60);

/// How far past a hook's own `timeout_ms` the worktree lock's time backstop
/// sits. The liveness check is the real rule; this only catches a directory
/// that never got an `owner.json` — a `SIGKILL` between `mkdir` and the
/// ownership write, or that write failing outright — where no pid was recorded.
const WORKTREE_STALE_MARGIN: Duration = Duration::from_secs(60);

/// How long a holder that has stopped saying anything is still believed on its
/// recorded pid alone.
///
/// §10 breaks a worktree lock "when the holder pid is dead", and the pid is the
/// only evidence there is — but it is evidence that expires. A machine that
/// loses power mid-hook leaks the directory with a pid inside, and after the
/// reboot that number belongs to some unrelated process, which answers
/// `kill(pid, 0)` exactly as the holder did. Believing it forever wedges the key
/// for good: nothing would ever break the lock again, and [`worktree_is_busy`]
/// would keep the block out of circulation with it.
///
/// The bound is on silence rather than on the lock's age, because age condemns
/// live hooks. A repo may commit any `timeout_ms` §4.6 accepts, a day included,
/// and a laptop suspended mid-hook advances `SystemTime` by however long the lid
/// was shut while the `Instant` the hook is killed on does not move at all —
/// both present a lock older than this whose holder is still working. A holder
/// that is still there says so every [`HOLDER_HEARTBEAT`], so a day of silence
/// is a crash whatever the pid says, while a bound anywhere near a hook's own
/// length would reclaim ports a live teardown is still using.
const HOLDER_TRUSTED_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// How often a holder re-records that it is still there, by touching its own
/// lock directory.
///
/// Two syscalls a second for the length of a hook, and they buy the only
/// evidence a contender can weigh against a stale-looking mtime (§5.3). The
/// period also bounds how long a holder looks silent after the machine resumes,
/// which is why [`break_stale`] listens for several of them before acting on
/// silence.
const HOLDER_HEARTBEAT: Duration = Duration::from_secs(1);

/// How much longer than its own staleness bound a worktree contender waits.
///
/// A wait that expires at the very instant the lock becomes breakable spends the
/// whole wait spinning, breaks the directory, and then gives up on the next
/// line — a quarter of an hour of nothing, and no hook run, because one
/// ownership write failed on a full `$STATE`. The slack has to cover the break
/// lock's own wait, the break itself, and one poll, so that the contender which
/// did the breaking is the one that takes the lock; [`LEDGER_WAIT`] buys the
/// ledger lock the same property against [`STALE_AFTER`].
const POST_BREAK_SLACK: Duration = Duration::from_secs(10);

/// Long enough that a crashed ledger holder is broken *within one wait* rather
/// than failing every claim on the machine for a minute first.
const LEDGER_WAIT: Duration = Duration::from_secs(75);

/// A caller with no hook of its own waits only for a holder already on its way
/// out: `LockGuard::drop` is one `remove_dir_all` from done, and catching it
/// turns a "paddock: busy" into a finished removal. A holder still inside its
/// hook cannot appear in any bound short of its own `timeout_ms`, and §5.6 has
/// an answer for that one that costs nobody a wait.
const NO_HOOK_WAIT: Duration = Duration::from_secs(1);

/// The break lock is held for milliseconds; a wait this long already means
/// something is badly wrong, and giving up returns us to plain retrying.
const BREAK_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct LockOpts {
    /// The age at which a lock naming *no* holder may be broken; `None` disables
    /// the time rule entirely. Under `break_on_dead_holder` that is all it
    /// governs — a lock whose `owner.json` is readable is judged on its holder:
    /// alive, and heard from within [`HOLDER_TRUSTED_FOR`] (§10).
    pub stale_after: Option<Duration>,
    pub break_on_dead_holder: bool,
    pub wait_timeout: Duration,
    pub poll: Duration,
    /// How often the holder touches its own lock directory while it lives, or
    /// `None` for a lock whose staleness is a pure clock rule. The ledger lock
    /// takes `None` deliberately: §5.3 breaks it at 60 s whether or not its
    /// holder is alive, and a heartbeat would make a living but wedged holder
    /// unbreakable and stall every claim on the machine behind it.
    pub heartbeat: Option<Duration>,
}

/// Released on `Drop`, on every ordinary exit path including panic — which is
/// §3.2's reason for choosing a language with RAII. A `SIGKILL` still leaks the
/// directory, which is what the staleness break exists for.
#[derive(Debug)]
pub struct LockGuard {
    dir: PathBuf,
    token: String,
    heartbeat: Option<Heartbeat>,
}

impl LockGuard {
    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Before anything else, and explicitly rather than by field order: the
        // heartbeat must not be touching a path this is about to remove, and a
        // beat landing after a break has installed a new holder would make
        // somebody else's lock look younger than it is.
        drop(self.heartbeat.take());

        // §5.3: a guard must not delete a lock it no longer owns. If this hook
        // overran and its lock was legitimately broken, deleting now would take
        // the *new* holder's lock with it.
        match read_owner(&self.dir) {
            Some(o) if o.token == self.token => {
                if let Err(e) = fs::remove_dir_all(&self.dir) {
                    loud(format!("could not release {}: {e}", self.dir.display()));
                }
            }
            Some(o) => loud(format!(
                "not releasing {}: it now belongs to pid {} (token {}), so our lock was broken \
                 while we still held it — work done under it may have raced",
                self.dir.display(),
                o.pid,
                o.token
            )),
            None => loud(format!(
                "not releasing {}: no readable owner file, so the lock is no longer ours to delete",
                self.dir.display()
            )),
        }
    }
}

/// The holder saying, on the only channel a contender reads, that it is still
/// there: the mtime of its own lock directory.
///
/// §5.3's evidence about a holder is its pid, and [`HOLDER_TRUSTED_FOR`] is how
/// long that evidence lasts without corroboration. This is the corroboration —
/// it is what makes that bound a measure of the holder's silence instead of a
/// measure of the wall clock, which no hook controls and a suspend moves by a
/// day.
#[derive(Debug)]
struct Heartbeat {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Heartbeat {
    fn spawn(dir: PathBuf, token: String, every: Duration) -> Heartbeat {
        let (stop, rx) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            // Nothing is ever sent: a disconnect is the guard going away, and
            // waiting on the channel rather than sleeping is what makes `Drop`
            // immediate instead of costing a period.
            while rx.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                // A directory that no longer names us is one somebody broke, and
                // refreshing it would hide the new holder's true age from the
                // next contender. There is also nothing left to keep alive.
                match read_owner(&dir) {
                    Some(o) if o.token == token => {}
                    _ => break,
                }
                if !touch(&dir) {
                    break;
                }
            }
        });
        Heartbeat {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        // The sender has to go first: joining a thread that is waiting on a
        // channel this still holds open would wait out the whole period, and on
        // the release path that is a hook's exit stalled for no reason.
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Owner {
    pid: i32,
    token: String,
    at: String,
    name: String,
}

/// What a contender saw of a lock at one instant. Staleness reads the
/// *directory's* mtime, never `owner.json`'s: there is a window after `mkdir` in
/// which the metadata file does not exist yet, and the directory's own mtime is
/// set atomically at creation (§5.3).
struct Observed {
    mtime: Option<SystemTime>,
    owner: Option<Owner>,
}

impl Observed {
    fn token(&self) -> Option<&str> {
        self.owner.as_ref().map(|o| o.token.as_str())
    }
}

pub fn acquire(state_dir: &Path, name: &str, opts: LockOpts) -> Result<LockGuard> {
    fs::create_dir_all(state_dir).ctx(format!("creating {}", state_dir.display()))?;
    let dir = lock_dir(state_dir, name);
    let deadline = Instant::now() + opts.wait_timeout;

    loop {
        match fs::create_dir(&dir) {
            Ok(()) => {
                let token = util::unique_token();
                let owner = Owner {
                    pid: process::id() as i32,
                    token: token.clone(),
                    at: util::now_iso8601(),
                    name: name.to_string(),
                };
                let body = serde_json::to_vec_pretty(&owner)?;

                if let Err(e) = util::write_atomic(&dir.join(OWNER_FILE), &body, None) {
                    // Deliberately not removing the directory: it may already be
                    // someone else's lock, and removing another holder's lock is
                    // exactly the double-allocation §5.3 forbids. The time rule
                    // will clean up an ownerless directory.
                    loud(format!(
                        "could not record ownership of {}: {e}; retrying",
                        dir.display()
                    ));
                } else if read_owner(&dir).map(|o| o.token == token).unwrap_or(false) {
                    let heartbeat = opts
                        .heartbeat
                        .map(|every| Heartbeat::spawn(dir.clone(), token.clone(), every));
                    return Ok(LockGuard {
                        dir,
                        token,
                        heartbeat,
                    });
                } else {
                    // §5.3's ownership confirmation: someone broke our lock and
                    // installed their own between `mkdir` and this read, so we do
                    // not hold it. This is what turns the residual break race
                    // from a silent double-allocation into a retry.
                    loud(format!(
                        "{} was taken from us between mkdir and the ownership check; retrying",
                        dir.display()
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if let Some(seen) = observe(&dir) {
                    if let Some(why) = staleness(&seen, &opts) {
                        break_stale(state_dir, name, &dir, &seen, &opts, why);
                    }
                }
            }
            Err(e) => {
                return Err(crate::err!("creating {}: {e}", dir.display()));
            }
        }

        if Instant::now() >= deadline {
            crate::bail!("{}", timeout_message(&dir, &opts));
        }
        thread::sleep(opts.poll);
    }
}

pub fn ledger_lock(state_dir: &Path) -> Result<LockGuard> {
    acquire(state_dir, LEDGER_LOCK_NAME, ledger_lock_opts())
}

/// SPEC §5.3's ledger policy in one place, so §10's "never on the 60 s rule for
/// a worktree" is a testable difference rather than a comment.
pub fn ledger_lock_opts() -> LockOpts {
    LockOpts {
        stale_after: Some(STALE_AFTER),
        break_on_dead_holder: false,
        wait_timeout: LEDGER_WAIT,
        poll: Duration::from_millis(15),
        // §5.3 gives this lock to whoever wants it after 60 s, holder alive or
        // not, precisely so one wedged read-modify-write cannot stop every claim
        // on the machine. A holder that could vouch for itself would defeat that.
        heartbeat: None,
    }
}

pub fn worktree_lock(
    state_dir: &Path,
    worktree_as_seen: &Path,
    hook_timeout_ms: u64,
) -> Result<LockGuard> {
    acquire(
        state_dir,
        &worktree_lock_name(worktree_as_seen),
        worktree_lock_opts(hook_timeout_ms),
    )
}

pub fn worktree_lock_opts(hook_timeout_ms: u64) -> LockOpts {
    let backstop = Duration::from_millis(hook_timeout_ms).saturating_add(WORKTREE_STALE_MARGIN);
    LockOpts {
        // Reached only for a directory that names no holder; liveness decides
        // every lock that does, so this number never judges another process's
        // hook by the length of ours.
        stale_after: Some(backstop),
        break_on_dead_holder: true,
        // A second event for the same worktree should wait out the first hook
        // rather than run beside it — and still have time left to take a
        // directory it broke on the way, which is what [`POST_BREAK_SLACK`] is
        // for.
        wait_timeout: backstop.saturating_add(POST_BREAK_SLACK),
        poll: Duration::from_millis(50),
        heartbeat: Some(HOLDER_HEARTBEAT),
    }
}

/// The worktree lock for a caller that will run no hook under it.
///
/// §5.6's removal with nothing staged is the one: it has an entry to release and
/// nothing to run, so it has no `timeout_ms` to size a queue or a backstop with,
/// and borrowing the default fifteen minutes makes it wait a quarter of an hour
/// to do work §5.5's prune does for free the moment the holder exits. It takes
/// nothing from a holder either — with no hook of its own it has no honest bound
/// to judge somebody else's by, and "release nothing, report" is what §5.6 asks
/// of it when the lock is theirs.
///
/// A directory that names *nobody* is not somebody else's hook, though. Nothing
/// runs under one — [`acquire`] hands out a guard only once the ownership write
/// has landed and read back — so it is a crash or a failed write on `$STATE`,
/// and this path is both the one that leaks them and, with the checkout already
/// gone, often the last event a key ever sees. Left unbreakable it is a key held
/// by nobody for good, and it splits the two readers: [`worktree_is_busy`]
/// frees the block after a minute while acquisition still declines, so §5.5
/// hands the ports on while §5.3 keeps refusing the key they belong to.
/// [`STALE_AFTER`] ages it out here too, the bound `worktree_is_busy` already
/// applies to the same evidence, so the two cannot disagree.
pub fn worktree_lock_no_hook(state_dir: &Path, worktree_as_seen: &Path) -> Result<LockGuard> {
    acquire(
        state_dir,
        &worktree_lock_name(worktree_as_seen),
        worktree_lock_no_hook_opts(),
    )
}

fn worktree_lock_no_hook_opts() -> LockOpts {
    LockOpts {
        stale_after: Some(STALE_AFTER),
        break_on_dead_holder: true,
        wait_timeout: NO_HOOK_WAIT,
        poll: Duration::from_millis(50),
        heartbeat: Some(HOLDER_HEARTBEAT),
    }
}

/// SPEC §5.3: `sha256(lexically-normalized worktree path as Herdr reported
/// it)[0..16]`, deliberately *not* §5.1's canonical identity.
///
/// `PADDOCK_ID` needs `fs::canonicalize`, which fails on `worktree.removed` once
/// the directory is gone; a lock keyed on it would either be underivable at
/// teardown or derive a *different* key than `created` used, leaving teardown
/// with no mutual exclusion at all. A purely lexical transform touches no
/// filesystem and yields the same key on every event.
pub fn worktree_lock_key(worktree_as_seen: &Path) -> String {
    let normalized = util::lexical_normalize(worktree_as_seen);
    util::sha256_hex(normalized.to_string_lossy().as_bytes())[..16].to_string()
}

pub fn worktree_lock_name(worktree_as_seen: &Path) -> String {
    lock_name_for_key(&worktree_lock_key(worktree_as_seen))
}

/// One statement of how a key becomes a lock directory name, since
/// [`worktree_is_busy_key`] reaches the same directory from a digest it was
/// handed rather than from a path it can hash.
fn lock_name_for_key(key: &str) -> String {
    format!("wt.{key}")
}

pub fn lock_dir(state_dir: &Path, name: &str) -> PathBuf {
    state_dir.join(format!("{name}.lock.d"))
}

/// Is a live process holding this worktree's lock right now?
///
/// A read-only peek, taking nothing. It exists so a script pane can say "setup
/// is still running" and wait, instead of starting a dev server against a
/// database that is still coming up. A lock whose holder is dead reads as free,
/// the same rule `worktree_lock` breaks on.
///
/// A directory whose `owner.json` has not landed reads as held, because it is a
/// lock a fraction of a second old and the cost of guessing "free" is a dev
/// server started against a half-built stack. It stops reading that way at
/// [`STALE_AFTER`]: past a minute the write is not late, it failed, and a pane
/// that believes a leaked directory prints "setup is still running" and waits
/// out the whole `timeout_ms` before starting anyway — on every `paddock run` in
/// that worktree until something takes the key, which once the checkout is gone
/// may be never. That is the same minute [`worktree_is_busy`] gives the same
/// evidence.
pub fn held_by_live_process(state_dir: &Path, worktree_as_seen: &Path) -> Option<i32> {
    let dir = lock_dir(state_dir, &worktree_lock_name(worktree_as_seen));
    if !dir.is_dir() {
        return None;
    }
    let seen = observe(&dir)?;
    match &seen.owner {
        Some(o) if util::is_process_alive(o.pid) => Some(o.pid),
        Some(_) => None,
        None => (!older_than(seen.mtime, STALE_AFTER)).then_some(0),
    }
}

/// Is a paddock process working under this worktree's lock right now?
///
/// The question [`crate::alloc::ledger::Ledger::prune`] has to ask before it
/// reclaims a block whose checkout is gone: Herdr deletes the checkout *before*
/// it fires `worktree.removed` (§5.6), so from that moment until the staged
/// teardown has finished and the entry has been released, the entry looks
/// exactly like the garbage prune exists to collect — and handing the block on
/// there gives the next worktree ports the old one's `docker compose down` is
/// still unwinding.
///
/// A `stat` and a read. It takes nothing and waits for nothing, so asking it
/// while the ledger lock is held does not invert §5.3's ordering; only
/// *acquiring* the worktree lock from in there would.
///
/// This is deliberately not [`held_by_live_process`], which answers the pane's
/// question and reports an `owner.json`-less directory as held forever. Here
/// that would let a `SIGKILL` landing between the `mkdir` and the ownership
/// write wedge a block against prune permanently, so an ownerless directory is
/// busy for 60 s and free afterwards. Nothing is *broken* by this rule — it only
/// decides whether a block may be reclaimed — so §5.3's ban on applying the 60 s
/// clock to the worktree lock is untouched.
///
/// A recorded pid ages out too, after [`HOLDER_TRUSTED_FOR`] of silence rather
/// than 60 s: a crash leaves the pid behind, a later process inherits the
/// number, and a block held out of circulation on that evidence never comes
/// back — the checkout is gone, so nothing will acquire the key again and settle
/// the question. Silence, not age, because a holder still working says so every
/// [`HOLDER_HEARTBEAT`]; the one live holder this can misread is one that has
/// not spoken since the machine resumed, for the beat it takes to speak again.
/// The bound is the one [`staleness`] uses, so prune stops honouring a lock at
/// the same moment acquisition would break it.
pub fn worktree_is_busy(state_dir: &Path, worktree_as_seen: &Path) -> bool {
    worktree_is_busy_key(state_dir, &worktree_lock_key(worktree_as_seen))
}

/// The same question asked of a key rather than a path, for a caller that holds
/// the digest and not the spelling it was made from.
///
/// §5.6's staged copies are stored under `teardown/<key>/` and a directory name
/// is not invertible, so a sweep of that tree can only name the lock a removal
/// of *that* copy would hold this way. Deriving the key twice from a path
/// instead would let the two namings drift apart, and a sweep that asked about
/// the wrong lock deletes a `0600` copy out from under the teardown that is
/// running it.
pub fn worktree_is_busy_key(state_dir: &Path, key: &str) -> bool {
    let dir = lock_dir(state_dir, &lock_name_for_key(key));
    let Some(seen) = observe(&dir) else {
        return false;
    };
    match &seen.owner {
        Some(o) => util::is_process_alive(o.pid) && !older_than(seen.mtime, HOLDER_TRUSTED_FOR),
        None => !older_than(seen.mtime, STALE_AFTER),
    }
}

fn observe(dir: &Path) -> Option<Observed> {
    let md = fs::metadata(dir).ok()?;
    Some(Observed {
        mtime: md.modified().ok(),
        owner: read_owner(dir),
    })
}

fn read_owner(dir: &Path) -> Option<Owner> {
    serde_json::from_slice(&fs::read(dir.join(OWNER_FILE)).ok()?).ok()
}

/// `elapsed` errors when the mtime is in the future, which a clock jump can
/// produce; that is not evidence of age, and every rule here errs towards
/// leaving the lock alone.
fn older_than(mtime: Option<SystemTime>, bound: Duration) -> bool {
    mtime
        .and_then(|m| m.elapsed().ok())
        .is_some_and(|age| age > bound)
}

/// Sets the lock directory's mtime to now — the one field a contender reads to
/// decide whether the holder has gone silent (§5.3). `false` means the
/// directory is no longer there to speak for, which is a broken or released
/// lock and nothing for a holder to keep refreshing.
fn touch(dir: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: `path` owns a NUL-terminated string that outlives the call, and a
    // null `times` is `utimes`' documented request for the current time.
    unsafe { libc::utimes(path.as_ptr(), std::ptr::null()) == 0 }
}

/// `Some(reason)` when this lock may be broken.
///
/// §10: a worktree lock is stale "when the holder pid is dead; **never** on the
/// 60 s rule", so a lock that names a holder is decided by that holder. The
/// number a contender carries describes the hook *it* is about to run, and using
/// it on somebody else's lock is how the four-minute Docker stack of §5.3 gets
/// broken open by whoever happens to arrive with a smaller budget — so the only
/// clock a named holder ever meets is [`HOLDER_TRUSTED_FOR`], which asks how
/// long *that holder* has been silent and not how long the lock has existed. A
/// pid outlives the process that recorded it, and after a reboot answers for a
/// stranger, which is the one thing liveness cannot see.
///
/// `stale_after` is left with the case no pid can decide: a directory whose
/// `owner.json` never landed at all.
fn staleness(seen: &Observed, opts: &LockOpts) -> Option<&'static str> {
    if opts.break_on_dead_holder {
        if let Some(o) = &seen.owner {
            // `is_process_alive` treats EPERM as alive on purpose: guessing
            // wrong here breaks a live 15-minute setup hook.
            if !util::is_process_alive(o.pid) {
                return Some("its holder process is gone");
            }
            return older_than(seen.mtime, HOLDER_TRUSTED_FOR)
                .then_some("its pid is alive but has not touched the lock for a day");
        }
    }
    match opts.stale_after {
        Some(after) if older_than(seen.mtime, after) => {
            Some("it is older than the staleness bound")
        }
        _ => None,
    }
}

/// SPEC §5.3's third lock. Two processes both judging a lock stale, both
/// removing it, and one deleting the other's *fresh* replacement is the bug this
/// exists to close — and renaming instead of removing narrows the window without
/// closing it, because `rename` succeeds again as soon as the path exists again.
fn break_stale(
    state_dir: &Path,
    name: &str,
    dir: &Path,
    before: &Observed,
    opts: &LockOpts,
    why: &str,
) {
    let Some(_break_guard) = acquire_break(state_dir, name, opts.poll) else {
        // Someone else is breaking right now. Fall back to plain retrying;
        // whatever they do, we will observe it on the next pass.
        return;
    };

    // A lock naming a live pid is only ever broken for silence (§5.3), and a
    // machine waking up manufactures silence that never happened: the mtime is
    // wall-clock, so a suspended laptop ages the directory by however long the
    // lid was shut, while the hook inside is killed on an `Instant` that did not
    // move. Listen for a few of the holder's heartbeats first — the comparison
    // below then sees the fresh mtime and leaves a working hook alone.
    if let Some(every) = opts.heartbeat {
        if before
            .owner
            .as_ref()
            .is_some_and(|o| util::is_process_alive(o.pid))
        {
            thread::sleep(every.saturating_mul(3));
        }
    }

    // Re-stat and re-decide *under* the break lock. Because at most one breaker
    // exists at a time, a second one arrives after the first has finished and
    // sees a fresh, live lock rather than a stale one.
    let Some(now) = observe(dir) else {
        return; // Already gone: someone else broke it, or the holder released.
    };
    if now.mtime != before.mtime || now.token() != before.token() {
        loud(format!(
            "abandoning the break of {}: it was already replaced while we waited",
            dir.display()
        ));
        return;
    }
    if staleness(&now, opts).is_none() {
        loud(format!(
            "abandoning the break of {}: it no longer looks stale",
            dir.display()
        ));
        return;
    }

    // Rename then delete, so the window in which the path is free is as short as
    // possible and the victim is never a directory someone just created.
    let victim = dir.with_file_name(format!("{name}.lock.d.broken.{}", util::unique_token()));
    match fs::rename(dir, &victim) {
        Ok(()) => {
            loud(format!(
                "broke stale lock {} ({why}; holder pid {}); it had been held since {}",
                dir.display(),
                now.owner.as_ref().map(|o| o.pid).unwrap_or(-1),
                now.owner
                    .as_ref()
                    .map(|o| o.at.clone())
                    .unwrap_or_else(|| "an unrecorded time".into())
            ));
            if let Err(e) = fs::remove_dir_all(&victim) {
                loud(format!("could not delete {}: {e}", victim.display()));
            }
        }
        Err(e) => loud(format!("could not break stale lock {}: {e}", dir.display())),
    }
}

struct BreakGuard(PathBuf);

impl Drop for BreakGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Plain `mkdir`, held only for the break itself, and broken by plain removal
/// after 60 s — which stops the regress rather than continuing it.
fn acquire_break(state_dir: &Path, name: &str, poll: Duration) -> Option<BreakGuard> {
    let path = state_dir.join(format!("{name}.break.d"));
    let deadline = Instant::now() + BREAK_WAIT;
    loop {
        match fs::create_dir(&path) {
            Ok(()) => return Some(BreakGuard(path)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let aged_out = fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|m| m.elapsed().ok())
                    .map(|age| age > STALE_AFTER)
                    .unwrap_or(false);
                if aged_out {
                    loud(format!("removing abandoned break lock {}", path.display()));
                    let _ = fs::remove_dir_all(&path);
                }
            }
            Err(_) => return None,
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(poll);
    }
}

fn timeout_message(dir: &Path, opts: &LockOpts) -> String {
    let held_by = match read_owner(dir) {
        Some(o) => format!("held by pid {} since {}", o.pid, o.at),
        None => "held by an unidentified process".to_string(),
    };
    format!(
        "timed out after {:.1}s waiting for {} ({held_by}); if that process is gone, \
         removing the directory by hand releases it",
        opts.wait_timeout.as_secs_f32(),
        dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::testsupport::TempDir;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn opts(stale_after: Option<Duration>, dead: bool, wait_ms: u64) -> LockOpts {
        LockOpts {
            stale_after,
            break_on_dead_holder: dead,
            wait_timeout: Duration::from_millis(wait_ms),
            poll: Duration::from_millis(5),
            heartbeat: None,
        }
    }

    fn plant(dir: &Path, pid: i32, token: &str) {
        fs::create_dir_all(dir).unwrap();
        let o = Owner {
            pid,
            token: token.into(),
            at: util::now_iso8601(),
            name: "planted".into(),
        };
        fs::write(dir.join(OWNER_FILE), serde_json::to_vec(&o).unwrap()).unwrap();
    }

    fn dead_pid() -> i32 {
        let mut child = process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        pid
    }

    /// Backdate a lock directory, so a rule measured in days can be tested in a
    /// millisecond.
    fn age_by(dir: &Path, by: Duration) {
        let when = SystemTime::now() - by;
        let secs = when
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t;
        let tv = libc::timeval {
            tv_sec: secs,
            tv_usec: 0,
        };
        let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
        let rc = unsafe { libc::utimes(path.as_ptr(), [tv, tv].as_ptr()) };
        assert_eq!(rc, 0, "backdating {}", dir.display());
    }

    #[test]
    fn acquire_creates_the_directory_and_drop_releases_it() {
        let td = TempDir::new("lock-basic");
        let g = acquire(td.path(), "ports", opts(Some(STALE_AFTER), false, 200)).unwrap();
        assert_eq!(g.path(), td.join("ports.lock.d"));
        assert!(g.path().join(OWNER_FILE).exists());
        assert_eq!(read_owner(g.path()).unwrap().token, g.token());
        assert_eq!(read_owner(g.path()).unwrap().pid, process::id() as i32);
        let dir = g.path().to_path_buf();
        drop(g);
        assert!(!dir.exists(), "the lock directory outlived its guard");
    }

    #[test]
    fn a_held_lock_makes_a_contender_time_out_with_a_useful_message() {
        let td = TempDir::new("lock-held");
        let g = acquire(td.path(), "ports", opts(Some(STALE_AFTER), false, 100)).unwrap();
        let e = acquire(td.path(), "ports", opts(Some(STALE_AFTER), false, 100)).unwrap_err();
        assert!(e.message().contains("ports.lock.d"), "{e}");
        assert!(
            e.message().contains(&format!("pid {}", process::id())),
            "{e}"
        );
        assert_eq!(
            read_owner(g.path()).unwrap().token,
            g.token(),
            "the contender must not have disturbed the holder"
        );
    }

    #[test]
    fn a_lock_past_its_time_bound_is_broken() {
        let td = TempDir::new("lock-stale-time");
        plant(&td.join("ports.lock.d"), process::id() as i32, "stale");
        thread::sleep(Duration::from_millis(60));

        let g = acquire(
            td.path(),
            "ports",
            opts(Some(Duration::from_millis(40)), false, 2_000),
        )
        .unwrap();
        assert_ne!(g.token(), "stale");
        assert_eq!(read_owner(g.path()).unwrap().token, g.token());
    }

    /// §5.3: the worktree lock breaks on a dead holder, not on a clock.
    #[test]
    fn a_lock_whose_holder_is_dead_is_broken_without_waiting_out_a_clock() {
        let td = TempDir::new("lock-dead");
        plant(&td.join("wt.abc.lock.d"), dead_pid(), "crashed");

        let started = Instant::now();
        let g = acquire(
            td.path(),
            "wt.abc",
            opts(Some(Duration::from_secs(3600)), true, 2_000),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_ne!(g.token(), "crashed");
    }

    /// The failure §5.3 calls out by name: a legitimate setup hook bringing up a
    /// Docker stack for four minutes must not have its lock broken.
    ///
    /// The contender's bound is deliberately *shorter* than the lock is old,
    /// because that is what the four-minute stack looks like to a later event
    /// arriving with its own smaller `timeout_ms`. Given a bound longer than the
    /// lock's age the time rule is dormant and this passes whether or not
    /// liveness is consulted at all — the whole point is that the live holder is
    /// what saves the lock here, and no clock could have.
    ///
    /// The sibling
    /// [`a_live_holder_survives_a_contender_whose_bound_is_shorter_than_the_lock_is_old`]
    /// asks the same question of a hand-planted `owner.json`; this one asks it of
    /// a real guard, so the answer has to survive the whole acquire/`Drop` path.
    #[test]
    fn a_live_holder_is_never_broken_while_it_still_runs() {
        let td = TempDir::new("lock-live");
        let g = acquire(
            td.path(),
            "wt.abc",
            opts(Some(Duration::from_millis(40)), true, 150),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(60));

        let e = acquire(
            td.path(),
            "wt.abc",
            opts(Some(Duration::from_millis(40)), true, 150),
        )
        .unwrap_err();
        assert!(e.message().contains("timed out"), "{e}");
        assert_eq!(
            read_owner(g.path()).unwrap().token,
            g.token(),
            "a live holder's lock was broken by a contender's own budget"
        );
    }

    /// §10's "never on the 60 s rule" generalized: a contender's bound describes
    /// its own hook, so a lock older than that bound is not evidence of anything
    /// about the process holding it. A removal arriving with a smaller
    /// `timeout_ms` than the setup it meets is the case that reaches this.
    #[test]
    fn a_live_holder_survives_a_contender_whose_bound_is_shorter_than_the_lock_is_old() {
        let td = TempDir::new("lock-live-shorter");
        let dir = td.join("wt.abc.lock.d");
        plant(&dir, process::id() as i32, "the-live-one");
        thread::sleep(Duration::from_millis(60));

        let e = acquire(
            td.path(),
            "wt.abc",
            opts(Some(Duration::from_millis(40)), true, 120),
        )
        .unwrap_err();
        assert!(e.message().contains("timed out"), "{e}");
        assert_eq!(
            read_owner(&dir).unwrap().token,
            "the-live-one",
            "a live holder's lock was broken by another process's budget"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The case the time backstop exists for, and the only one it still decides:
    /// a `SIGKILL` between `mkdir` and the ownership write leaves a directory
    /// naming nobody, and nothing but a clock can ever clear it.
    #[test]
    fn a_directory_that_names_no_holder_is_still_broken_by_the_time_backstop() {
        let td = TempDir::new("lock-ownerless");
        fs::create_dir_all(td.join("wt.abc.lock.d")).unwrap();
        thread::sleep(Duration::from_millis(60));

        let g = acquire(
            td.path(),
            "wt.abc",
            opts(Some(Duration::from_millis(40)), true, 2_000),
        )
        .unwrap();
        assert_eq!(read_owner(g.path()).unwrap().token, g.token());
    }

    /// §5.3's pid is evidence that expires. A crash leaks the directory, a
    /// reboot hands the number to something else, and both readers have to stop
    /// believing it — prune so the block returns, acquisition so the key is
    /// usable again.
    #[test]
    fn an_owner_older_than_any_hook_stops_being_believed() {
        let td = TempDir::new("lock-recycled");
        let wt = td.child_dir("feature-a");
        let dir = td.join(&format!("wt.{}.lock.d", worktree_lock_key(&wt)));
        plant(&dir, process::id() as i32, "recycled");
        age_by(&dir, HOLDER_TRUSTED_FOR + Duration::from_secs(60));

        assert!(
            !worktree_is_busy(td.path(), &wt),
            "a recycled pid pins the block against prune for good"
        );
        // An hour-long backstop cannot explain a break here, so only the holder
        // rule can: the lock is a day older than any bound this passes.
        let g = acquire(
            td.path(),
            &worktree_lock_name(&wt),
            opts(Some(Duration::from_secs(3600)), true, 2_000),
        )
        .unwrap();
        assert_eq!(read_owner(g.path()).unwrap().token, g.token());
    }

    /// The day in [`HOLDER_TRUSTED_FOR`] bounds the holder's silence, and a
    /// working holder is never silent: it touches its own lock directory as it
    /// goes. Wall-clock age cannot stand in for that. §4.6 accepts any
    /// `timeout_ms` a repo commits, a day included, and a laptop suspended
    /// mid-hook advances `SystemTime` by however long the lid was shut while the
    /// `Instant` the hook is killed on does not move — both leave a live hook
    /// holding a lock that reads a day old, and breaking it hands the ports that
    /// hook is binding to the next worktree.
    #[test]
    fn a_holder_past_the_trust_bound_keeps_its_lock_by_saying_it_is_there() {
        let td = TempDir::new("lock-heartbeat");
        let wt = td.child_dir("feature-a");
        let dir = td.join(&format!("wt.{}.lock.d", worktree_lock_key(&wt)));

        let g = worktree_lock(td.path(), &wt, 1_000).unwrap();
        // A day of suspend, or a `timeout_ms` a day long, presents exactly this:
        // a hook still running behind a lock that reads a day old.
        age_by(&dir, HOLDER_TRUSTED_FOR + Duration::from_secs(3600));

        let deadline = Instant::now() + HOLDER_HEARTBEAT * 5;
        while older_than(observe(&dir).unwrap().mtime, HOLDER_TRUSTED_FOR) {
            assert!(
                Instant::now() < deadline,
                "the holder never said it was still there"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            worktree_is_busy(td.path(), &wt),
            "prune would reclaim the block a live hook is binding"
        );

        let e = acquire(
            td.path(),
            &worktree_lock_name(&wt),
            opts(Some(Duration::from_secs(3600)), true, 200),
        )
        .unwrap_err();
        assert!(e.message().contains("timed out"), "{e}");
        assert_eq!(
            read_owner(&dir).unwrap().token,
            g.token(),
            "a live holder's lock was broken by the wall clock"
        );
    }

    /// The other half of the same hazard, at the one instant the heartbeat
    /// cannot cover: a machine resuming has not yet given the holder a chance to
    /// speak, so a hook mid-run looks a day silent to anything that looks right
    /// then. A breaker therefore listens before it acts.
    #[test]
    fn a_break_for_silence_is_abandoned_when_the_holder_speaks() {
        let td = TempDir::new("lock-resume");
        let dir = td.join("wt.abc.lock.d");
        plant(&dir, process::id() as i32, "the-suspended-one");
        age_by(&dir, HOLDER_TRUSTED_FOR + Duration::from_secs(3600));

        // Stands in for the holder's own heartbeat thread. It waits for the
        // break lock, so the touch lands after the contender has committed to
        // breaking rather than before it ever looked, and then dawdles a beat:
        // a breaker that acts on silence without listening has carried the
        // directory off by then, and `touch` is what says so.
        let speaking = {
            let dir = dir.clone();
            let breaking = td.join("wt.abc.break.d");
            thread::spawn(move || {
                let until = Instant::now() + Duration::from_secs(5);
                while Instant::now() < until && !breaking.is_dir() {
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(breaking.is_dir(), "the contender never tried to break it");
                thread::sleep(Duration::from_millis(30));
                assert!(
                    touch(&dir),
                    "the lock was carried off before it could speak"
                );
            })
        };

        let e = acquire(
            td.path(),
            "wt.abc",
            LockOpts {
                heartbeat: Some(Duration::from_millis(100)),
                ..opts(Some(Duration::from_secs(3600)), true, 600)
            },
        )
        .unwrap_err();
        speaking.join().unwrap();

        assert!(e.message().contains("timed out"), "{e}");
        assert_eq!(
            read_owner(&dir).unwrap().token,
            "the-suspended-one",
            "a holder that spoke up mid-break was broken anyway"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// §5.6's removal with nothing staged is often the last event a key ever
    /// sees — the checkout is gone, so no `created` will visit it again — and
    /// [`acquire`] leaves an ownerless directory behind whenever the ownership
    /// write fails, which is this path's own failure mode. A caller that cannot
    /// break one wedges the key for good, including one it leaked itself.
    #[test]
    fn a_removal_with_no_hook_breaks_a_directory_that_names_nobody() {
        let td = TempDir::new("lock-no-hook-ownerless");
        let wt = td.child_dir("feature-a");
        let dir = td.join(&format!("wt.{}.lock.d", worktree_lock_key(&wt)));
        fs::create_dir_all(&dir).unwrap();
        age_by(&dir, STALE_AFTER + Duration::from_secs(1));

        let g = worktree_lock_no_hook(td.path(), &wt).unwrap();
        assert_eq!(read_owner(g.path()).unwrap().token, g.token());
    }

    /// A pane waits on this answer for a whole `timeout_ms` before it gives up
    /// and starts anyway, on every `paddock run` in the worktree. A directory
    /// nobody ever claimed must therefore stop reading as held, or a single
    /// failed ownership write costs every later pane that wait.
    #[test]
    fn a_pane_stops_waiting_on_a_directory_that_never_got_an_owner() {
        let td = TempDir::new("lock-pane-ownerless");
        let wt = td.child_dir("feature-a");
        let dir = td.join(&format!("wt.{}.lock.d", worktree_lock_key(&wt)));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            held_by_live_process(td.path(), &wt),
            Some(0),
            "a lock a fraction of a second old is a lock"
        );

        age_by(&dir, STALE_AFTER + Duration::from_secs(1));
        assert_eq!(
            held_by_live_process(td.path(), &wt),
            None,
            "every pane in this worktree waits out timeout_ms on a lock nobody holds"
        );
    }

    /// §10: "Lock broken out from under a slow hook → token mismatch on release;
    /// guard declines to delete, logs loudly."
    #[test]
    fn a_guard_declines_to_delete_a_lock_it_no_longer_owns() {
        let td = TempDir::new("lock-stolen");
        let g = acquire(td.path(), "ports", opts(Some(STALE_AFTER), false, 200)).unwrap();
        let dir = g.path().to_path_buf();

        // Exactly what a legitimate break followed by a new holder looks like.
        fs::remove_dir_all(&dir).unwrap();
        plant(&dir, 1, "someone-else");

        drop(g);
        assert!(dir.exists(), "the guard deleted the new holder's lock");
        assert_eq!(read_owner(&dir).unwrap().token, "someone-else");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// §12: two breakers racing on one stale lock — the second must not carry
    /// off the first's fresh replacement. Threads are fine here because
    /// `break_on_dead_holder` is off, so nothing depends on the pids differing.
    #[test]
    fn two_breakers_race_and_the_second_leaves_the_first_replacement_alone() {
        let td = TempDir::new("lock-race");
        let state = td.path().to_path_buf();
        let dir = state.join("race.lock.d");
        plant(&dir, process::id() as i32, "the-stale-one");

        let stale_after = Duration::from_millis(500);
        thread::sleep(Duration::from_millis(650));

        let stolen = Arc::new(AtomicBool::new(false));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let state = state.clone();
                let stolen = Arc::clone(&stolen);
                thread::spawn(move || {
                    let g = acquire(
                        &state,
                        "race",
                        LockOpts {
                            stale_after: Some(stale_after),
                            break_on_dead_holder: false,
                            wait_timeout: Duration::from_secs(10),
                            poll: Duration::from_millis(5),
                            heartbeat: None,
                        },
                    )
                    .expect("acquiring the broken-open lock");

                    // Hold well inside the staleness bound, so no *legitimate*
                    // break can happen here: anything that replaces this lock
                    // did so through the race under test.
                    for _ in 0..10 {
                        thread::sleep(Duration::from_millis(10));
                        let on_disk = read_owner(&state.join("race.lock.d")).map(|o| o.token);
                        if on_disk.as_deref() != Some(g.token()) {
                            stolen.store(true, Ordering::SeqCst);
                        }
                    }
                    g.token().to_string()
                })
            })
            .collect();

        let tokens: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(
            !stolen.load(Ordering::SeqCst),
            "a racing breaker carried off a fresh lock while it was held"
        );
        assert_ne!(tokens[0], tokens[1], "both threads reported the same token");
        assert!(!tokens.contains(&"the-stale-one".to_string()));
        assert!(
            !dir.exists(),
            "the lock directory leaked after both releases"
        );
        assert!(
            !state.join("race.break.d").exists(),
            "the break lock leaked"
        );
    }

    #[test]
    fn the_worktree_key_is_lexical_and_survives_the_directory_disappearing() {
        let td = TempDir::new("lock-key");
        let wt = td.child_dir("feature-a");

        let while_present = worktree_lock_key(&wt);
        fs::remove_dir_all(&wt).unwrap();
        assert!(fs::canonicalize(&wt).is_err());
        assert_eq!(
            while_present,
            worktree_lock_key(&wt),
            "the key must not depend on the directory existing"
        );

        assert_eq!(while_present.len(), 16);
        assert!(while_present.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            worktree_lock_key(Path::new("/a/b/")),
            worktree_lock_key(Path::new("/a/./c/../b"))
        );
        assert_ne!(
            worktree_lock_key(Path::new("/a/b")),
            worktree_lock_key(Path::new("/a/c"))
        );
    }

    /// §10's two staleness rows, pinned as policy rather than prose: the ledger
    /// lock uses the 60 s clock and never liveness; the worktree lock uses
    /// liveness and a backstop that can never be shorter than the hook it is
    /// protecting.
    #[test]
    fn the_two_lock_policies_differ_exactly_as_the_spec_requires() {
        let l = ledger_lock_opts();
        assert_eq!(l.stale_after, Some(Duration::from_secs(60)));
        assert!(!l.break_on_dead_holder);
        assert!(
            l.wait_timeout > Duration::from_secs(60),
            "a stale ledger lock must be breakable within one wait"
        );
        assert_eq!(
            l.heartbeat, None,
            "a ledger holder that could vouch for itself outlasts the 60 s rule \
             and stalls every claim on the machine"
        );

        let hook_ms = 900_000; // §4.6's default timeout_ms
        let w = worktree_lock_opts(hook_ms);
        assert!(w.break_on_dead_holder);
        assert!(
            w.stale_after.unwrap() > Duration::from_millis(hook_ms),
            "the worktree backstop must outlast the hook it protects"
        );
        assert!(w.stale_after.unwrap() > Duration::from_secs(60));
        assert!(
            w.wait_timeout > w.stale_after.unwrap(),
            "a contender whose wait ends the instant it may break spends the whole \
             wait spinning, breaks the lock, and reports busy on the next line"
        );
        assert_eq!(w.heartbeat, Some(HOLDER_HEARTBEAT));

        // §5.6's removal with nothing staged: a holder's own liveness is the
        // whole rule, since no hook of this caller's could size a bound for
        // somebody else's. A directory naming nobody is not a hook, and ages out
        // exactly as it does for `worktree_is_busy`.
        let n = worktree_lock_no_hook_opts();
        assert!(n.break_on_dead_holder);
        assert_eq!(n.stale_after, Some(STALE_AFTER));
        assert!(
            n.wait_timeout < Duration::from_secs(60),
            "a removal with no hook to run must not queue for one"
        );
        assert_eq!(n.heartbeat, Some(HOLDER_HEARTBEAT));
    }

    #[test]
    fn the_worktree_lock_lives_at_the_wt_key_path() {
        let td = TempDir::new("lock-wt");
        let wt = td.child_dir("feature-a");
        let g = worktree_lock(td.path(), &wt, 1_000).unwrap();
        assert_eq!(
            g.path(),
            td.join(&format!("wt.{}.lock.d", worktree_lock_key(&wt)))
        );
        drop(g);
        assert!(!td
            .join(&format!("wt.{}.lock.d", worktree_lock_key(&wt)))
            .exists());
    }

    /// The three answers prune depends on: held by a live holder, released, and —
    /// the one that must not wedge a machine — left behind by a crash.
    #[test]
    fn a_worktree_reads_busy_only_while_a_live_holder_has_its_lock() {
        let td = TempDir::new("lock-busy");
        let wt = td.child_dir("feature-a");
        let dir = td.join(&format!("wt.{}.lock.d", worktree_lock_key(&wt)));
        assert!(!worktree_is_busy(td.path(), &wt));

        let g = worktree_lock(td.path(), &wt, 1_000).unwrap();
        assert!(worktree_is_busy(td.path(), &wt));
        drop(g);
        assert!(!worktree_is_busy(td.path(), &wt));

        plant(&dir, dead_pid(), "crashed");
        assert!(
            !worktree_is_busy(td.path(), &wt),
            "a crashed holder wedges prune forever"
        );
        fs::remove_dir_all(&dir).unwrap();

        // A directory with no owner file yet is a lock a fraction of a second old.
        fs::create_dir_all(&dir).unwrap();
        assert!(worktree_is_busy(td.path(), &wt));
    }
}
