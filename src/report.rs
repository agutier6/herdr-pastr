//! SPEC §9. A hook runs inside an async plugin command with no terminal
//! attached, so if paddock does not say what happened, nothing does.
//!
//! Four surfaces, in increasing order of intrusiveness: a per-worktree log file,
//! a sidebar token, a notification, and — for scripts — the pane itself.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::ctx::Runtime;
use crate::herdr::Client;
use crate::util;

/// SPEC §9 keeps the most recent 20 logs per worktree, which is enough to see
/// a flapping reopen hook and small enough that nothing needs a cleanup job.
const KEEP_LOGS: usize = 20;

/// The most one log may hold before the next event for that worktree empties
/// it.
///
/// SPEC §6 hands a hook the log file itself, so whatever the hook backgrounds
/// keeps appending to it for the rest of its life — long after paddock exited.
/// A dev server in a crash-restart loop, or a watcher at a megabyte a second,
/// is tens of gigabytes over a workday inside `$HERDR_PLUGIN_STATE_DIR` on
/// someone's home filesystem. SPEC §9's bound is a file count, and twenty files
/// bound nothing while one of them may grow without limit. Four megabytes is
/// also the largest thing `paddock.logs` can read into memory and print into a
/// pane, which is the other end of the same file.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// A log carries no write bit: paddock and the hook write through descriptors
/// they already hold, and nobody re-opens it by name.
///
/// On Linux `/dev/stdout` and `/dev/fd/1` are symlinks into `/proc/self/fd`,
/// and opening one is a fresh open of the file behind that descriptor — with
/// `O_TRUNC` for `echo x > /dev/stdout` or `… | tee /dev/stdout`, both ordinary
/// things for a hook to do. Because SPEC §6 makes fd 1 the log itself, that
/// truncation throws away everything written so far, including the ERROR line
/// the failure notification is about to point at, and what is left reads as an
/// unremarkable log that started later. The re-open re-checks the mode, so a
/// file with no write bit refuses it with `EACCES` and the log survives, while
/// the descriptor the hook inherited — checked when paddock opened it — keeps
/// working. Root bypasses the check, so this narrows the exposure rather than
/// closing it; the path cannot be hidden from `/proc/self/fd`.
const LOG_MODE: u32 = 0o400;

/// The workspace sidebar token paddock owns.
pub const TOKEN: &str = "paddock";
/// A second token for the `primary` link, so the block and the link can both be
/// visible without one overwriting the other.
pub const LINK_TOKEN: &str = "paddock_link";

#[derive(Default)]
pub struct Sink {
    file: Option<File>,
    /// A hook that fails because the disk filled is exactly the hook whose log
    /// SPEC §9 promises, and it is exactly the log that stopped growing: the
    /// ERROR line describing the failure is itself what ENOSPC rejects. The
    /// write is the only place that ever learns this, so it is recorded here —
    /// a flag, because the hot path is every line a hook's own descriptor
    /// carries and a disk with no room left is no place to allocate.
    write_failed: bool,
}

impl Sink {
    /// One `write` per message, never one per fragment.
    ///
    /// A hook writes into this same file through its own descriptor while
    /// paddock is writing these lines, and the log is opened `O_APPEND`, which
    /// makes a single write atomic against another writer but says nothing
    /// about six of them. `writeln!` on a `File` is unbuffered and emits one
    /// syscall per format piece — stamp, space, level, space, line, newline —
    /// so a hook printing at the same moment lands inside paddock's own
    /// sentence and neither line can be read back.
    pub fn write_line(&mut self, level: &str, msg: &str) {
        let Some(f) = self.file.as_mut() else { return };
        let stamp = util::now_iso8601();
        let mut buf = String::new();
        for line in msg.lines() {
            buf.push_str(&format!("{stamp} {level} {line}\n"));
        }
        if f.write_all(buf.as_bytes()).is_err() {
            self.write_failed = true;
        }
    }

    /// Whether every line handed to this sink is in the file.
    ///
    /// A failed `write_all` may still have put part of the buffer down, so one
    /// error is enough to make the whole file an unreliable account of the run;
    /// the descriptor stays open because space can come back and a later line
    /// is still worth recording.
    fn intact(&self) -> bool {
        self.file.is_some() && !self.write_failed
    }

    /// A second descriptor on the same open log, for a child to write into.
    fn dup(&self) -> Option<File> {
        self.file.as_ref()?.try_clone().ok()
    }
}

pub struct Reporter {
    sink: Arc<Mutex<Sink>>,
    path: Option<PathBuf>,
    client: Option<Client>,
    workspace_id: Option<String>,
    /// Mirrored to stderr, which Herdr captures into the plugin command log —
    /// the surface `herdr plugin log list` shows.
    echo: bool,
}

impl Reporter {
    /// Opening a log is itself state, so this must only be called once SPEC
    /// §3.1's config check has passed.
    pub fn open(rt: &Runtime, id: &str, event: &str, workspace_id: Option<&str>) -> Reporter {
        let dir = rt.logs_dir().join(id);
        let path = fs::create_dir_all(&dir).ok().map(|_| {
            dir.join(format!(
                "{event}-{}.log",
                util::compact_stamp(util::unix_secs())
            ))
        });

        let file = path.as_ref().and_then(|p| open_log(p));
        // A path is only worth naming once the file behind it exists. `path` is
        // `Some` as soon as the directory was made, but the open still fails on
        // a read-only state directory, a full disk, or a logs directory left
        // root-owned by an earlier run — and `log_hint` would then send someone
        // to an empty path while `paddock.logs` in the same worktree says there
        // is no log at all.
        let opened = file.is_some();
        if let Some(p) = path.as_ref().filter(|_| opened) {
            reclaim_logs(&dir, p);
        }

        Reporter {
            sink: Arc::new(Mutex::new(Sink {
                file,
                ..Sink::default()
            })),
            path: path.filter(|_| opened),
            client: Client::connect(rt).ok(),
            workspace_id: workspace_id
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| rt.effective_workspace_id()),
            echo: true,
        }
    }

    /// A reporter that writes nowhere. Used by paths that must stay silent, and
    /// by tests.
    pub fn silent() -> Reporter {
        Reporter {
            sink: Arc::new(Mutex::new(Sink::default())),
            path: None,
            client: None,
            workspace_id: None,
            echo: false,
        }
    }

    /// The log file itself, as a child's stdout or stderr.
    ///
    /// SPEC §6 promises a hook's output is captured to the log, and handing it
    /// the file rather than a pipe is what keeps that promise for anything the
    /// hook leaves running: a pipe has a reader, paddock is that reader, and
    /// paddock exits — a backgrounded dev server that inherited fd 1 then dies
    /// of SIGPIPE on its next write, seconds after the user was told setup
    /// succeeded. A descriptor on a file has nobody to lose.
    ///
    /// `None` — a silent reporter, or a log that could not be opened — becomes
    /// `/dev/null` rather than an inherited descriptor. Inheriting would send
    /// the output to the pipe Herdr reads paddock's own stdout through, which
    /// is the same pipe closing under the same descendant, one indirection
    /// further away.
    ///
    /// [`Reporter::open`] opens the log `O_APPEND`, and that is what makes a
    /// shared open file description safe: every write lands at the end whatever
    /// the offset says, so a hook seeking on fd 1 cannot land on top of
    /// paddock's own lines. Opening it by name is the one way past that, and
    /// [`LOG_MODE`] is what closes it.
    pub fn hook_output(&self) -> Stdio {
        match self.sink.lock().ok().and_then(|s| s.dup()) {
            Some(f) => Stdio::from(f),
            None => Stdio::null(),
        }
    }

    /// The log worth reading, which is a narrower question than the log that
    /// was opened.
    ///
    /// A setup hook that fails by filling the disk takes the log down with it,
    /// and the ERROR line explaining the failure is the first casualty: the
    /// file is there, and the sentence the reader came for is not. SPEC §9's
    /// point is that a hook with no terminal says nothing unless paddock does,
    /// so a path is only an answer while writes to it are landing. A poisoned
    /// lock counts against the log for the same reason — a panic mid-write
    /// leaves a file nothing here can vouch for.
    pub fn log_path(&self) -> Option<&Path> {
        self.path
            .as_deref()
            .filter(|_| self.sink.lock().map(|s| s.intact()).unwrap_or(false))
    }

    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    /// The line a failed hook's notification carries so a human can find the
    /// output.
    ///
    /// `None` means no log file was opened, and pointing at `paddock.logs` then
    /// sends someone to a surface that answers "No hook logs for <id> yet" —
    /// two contradictory statements about one failure. The stderr mirror is
    /// where the output did survive.
    ///
    /// A log that opened and then stopped accepting writes needs a third
    /// sentence rather than that one: the file is still on disk, so
    /// `paddock.logs` still lists it, and someone told nothing could be opened
    /// would be reading a log paddock denies exists. Naming what went wrong is
    /// also the more useful hint, because a disk with no room left is usually
    /// why the hook failed in the first place.
    pub fn log_hint(&self) -> String {
        match (self.log_path(), self.path.is_some()) {
            (Some(p), _) => format!("Log: {}", p.display()),
            (None, true) => "The log could not be written to the end (the disk may be full); \
                 see herdr plugin log list"
                .into(),
            (None, false) => "No log file could be opened; see herdr plugin log list".into(),
        }
    }

    pub fn line(&mut self, msg: &str) {
        self.emit("INFO", msg);
    }

    pub fn warn(&mut self, msg: &str) {
        self.emit("WARN", msg);
    }

    pub fn error(&mut self, msg: &str) {
        self.emit("ERROR", msg);
    }

    fn emit(&mut self, level: &str, msg: &str) {
        if let Ok(mut s) = self.sink.lock() {
            s.write_line(level, msg);
        }
        if self.echo {
            eprintln!("paddock {}: {msg}", level.to_lowercase());
        }
    }

    /// One notification per completed hook (SPEC §9). Failures to notify are
    /// logged rather than escalated: losing a toast must not fail a setup that
    /// otherwise worked.
    pub fn notify(&mut self, title: &str, body: &str) {
        let result = match &self.client {
            Some(c) => c.notify(title, Some(body)),
            None => Ok(()),
        };
        if let Err(e) = result {
            self.emit("WARN", &format!("could not show a notification: {e}"));
        }
        self.emit("INFO", &format!("notify: {title} — {body}"));
    }

    pub fn token(&mut self, value: &str) {
        self.set_tokens(&[(TOKEN.to_string(), Some(value.to_string()))]);
    }

    pub fn link_token(&mut self, value: &str) {
        self.set_tokens(&[(LINK_TOKEN.to_string(), Some(value.to_string()))]);
    }

    pub fn clear_tokens(&mut self) {
        self.set_tokens(&[(TOKEN.to_string(), None), (LINK_TOKEN.to_string(), None)]);
    }

    fn set_tokens(&mut self, tokens: &[(String, Option<String>)]) {
        let (Some(c), Some(ws)) = (&self.client, &self.workspace_id) else {
            return;
        };
        if let Err(e) = c.workspace_report(ws, tokens, None) {
            self.emit("WARN", &format!("could not set the sidebar token: {e}"));
        }
    }
}

/// A notification when there is no reporter yet — a malformed config, say,
/// where opening a log would itself be the first state written.
pub fn notify_best_effort(rt: &Runtime, title: &str, body: Option<&str>) {
    if let Ok(c) = Client::connect(rt) {
        let _ = c.notify(title, body);
    }
}

/// The log this run will write, opened for append and left at [`LOG_MODE`].
///
/// Two events for one worktree inside the same second land on the same
/// `{event}-{stamp}.log`, so the second of them meets a file the first left
/// with no write bit and `create(true).append(true)` returns `EACCES`. That run
/// would then have no log at all — its hook's output to `/dev/null`, its
/// notification saying none could be opened — over a file paddock owns and can
/// simply take back. The mode goes on again afterwards, because the run that
/// heals the file is also the run that hands a hook its descriptor.
fn open_log(path: &Path) -> Option<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    set_create_mode(&mut opts);
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            set_log_mode(path, 0o600)?;
            opts.open(path).ok()?
        }
        Err(_) => return None,
    };
    let _ = set_log_mode(path, LOG_MODE);
    Some(file)
}

#[cfg(unix)]
fn set_create_mode(opts: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt as _;
    opts.mode(LOG_MODE);
}

#[cfg(not(unix))]
fn set_create_mode(_opts: &mut OpenOptions) {}

#[cfg(unix)]
fn set_log_mode(path: &Path, mode: u32) -> Option<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).ok()
}

#[cfg(not(unix))]
fn set_log_mode(_path: &Path, _mode: u32) -> Option<()> {
    Some(())
}

/// Both bounds on a worktree's logs directory — SPEC §9's count of 20 and
/// [`MAX_LOG_BYTES`] — applied just after this run's log was created.
///
/// An event is the only moment paddock is running for that worktree, so it is
/// the only place either bound can be applied at all: the writes that breach
/// them arrive through a descriptor paddock handed out and never sees again,
/// and a check on that path would be a check per line of a hook's output.
/// Between events, a log may exceed [`MAX_LOG_BYTES`]; the next event for the
/// worktree reclaims it.
fn reclaim_logs(dir: &Path, live: &Path) {
    let logs = logs_in(dir);
    prune_logs(&logs, live);
    // After pruning, so that emptying a log does not make it look like one
    // something is still writing to and spare it from the count.
    for log in &logs {
        cap_log_size(log);
    }
}

/// SPEC §9's count of 20, over the logs nothing is still writing to.
///
/// `live` is this run's own log and is never a candidate however the ordering
/// comes out: two events inside one second share a stamp, so even a
/// chronological sort can leave today's log in the oldest slice, and unlinking
/// it would send the rest of the hook's output to a deleted inode and leave the
/// path in `log_hint` pointing at nothing.
///
/// An older run's log can have a writer too. SPEC §6 gives a hook the log file
/// itself, so a dev server backgrounded twenty events ago still appends to the
/// log of the run that started it; unlinking that one sends everything it says
/// from then on to an inode nobody can open — invisible to `paddock.logs`,
/// invisible to `du`, and gone when the process finally exits. Nothing but its
/// own run's descendants writes to an old log, so a candidate touched more
/// recently than the oldest log being kept has one of them behind it, and it
/// stays until it falls quiet.
fn prune_logs(logs: &[PathBuf], live: &Path) {
    if logs.len() <= KEEP_LOGS {
        return;
    }
    let cut = logs.len() - KEEP_LOGS;
    let settled = mtime(&logs[cut]);
    for old in &logs[..cut] {
        if old == live {
            continue;
        }
        if let (Some(touched), Some(settled)) = (mtime(old), settled) {
            if touched > settled {
                continue;
            }
        }
        let _ = fs::remove_file(old);
    }
}

/// Empty a log that outgrew [`MAX_LOG_BYTES`], leaving the file where it is.
///
/// The process filling it is usually not paddock but something a hook
/// backgrounded, holding a descriptor on this exact file (SPEC §6). Unlinking
/// would free the space only once that process exits and lose every line it
/// writes until then; truncating keeps its descriptor pointing at a file a
/// human can still read, and `O_APPEND` puts its next line at the front of the
/// emptied file rather than four megabytes into a hole. The note is what stops
/// the result from reading as a corrupt log that begins mid-sentence.
fn cap_log_size(path: &Path) {
    let Ok(meta) = fs::metadata(path) else { return };
    if meta.len() <= MAX_LOG_BYTES {
        return;
    }
    let Some(mut f) = open_log(path) else { return };
    if f.set_len(0).is_err() {
        return;
    }
    // One write, for the reason `Sink::write_line` gives.
    let note = format!(
        "{} WARN paddock emptied this log: it passed the {MAX_LOG_BYTES} byte cap at {} bytes\n",
        util::now_iso8601(),
        meta.len(),
    );
    let _ = f.write_all(note.as_bytes());
}

/// When a log was last written. `None` counts against sparing it: a file
/// nothing can stat is not a file something is writing.
fn mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

/// The most recent log for a worktree, for `paddock.logs`.
pub fn latest_log(rt: &Runtime, id: &str) -> Option<PathBuf> {
    logs_in(&rt.logs_dir().join(id)).pop()
}

/// Every log in `dir`, oldest first.
///
/// The name is `{event}-{stamp}.log`, so the event sorts ahead of the clock: a
/// plain lexical sort puts every `manual-setup` before every `opened` however
/// long ago each ran. Only the stamp is chronological, so only the stamp is
/// compared, with the name as a tie-break so equal seconds still order the same
/// way twice. A name without a stamp is not paddock's and sorts oldest, which
/// makes it the first thing pruning reclaims.
fn logs_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut logs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .collect();
    logs.sort_by(|a, b| {
        stamp_of(a)
            .cmp(&stamp_of(b))
            .then_with(|| a.file_name().cmp(&b.file_name()))
    });
    logs
}

/// The `YYYYMMDD-HHMMSS` a log name ends with, as written by
/// [`util::compact_stamp`].
fn stamp_of(path: &Path) -> Option<&str> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".log")?;
    let (head, time) = stem.rsplit_once('-')?;
    let (_, date) = head.rsplit_once('-')?;
    let digits = |f: &str, n: usize| f.len() == n && f.bytes().all(|c| c.is_ascii_digit());
    (digits(date, 8) && digits(time, 6)).then(|| &stem[stem.len() - 15..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_are_pruned_to_the_most_recent_twenty() {
        let dir = std::env::temp_dir().join(format!("paddock-log-{}", util::unique_token()));
        fs::create_dir_all(&dir).unwrap();
        for i in 0..25 {
            fs::write(
                dir.join(format!("created-2026080{}-{:06}.log", i / 10, i)),
                b"x",
            )
            .unwrap();
        }
        fs::write(dir.join("notalog.txt"), b"x").unwrap();
        prune_logs(&logs_in(&dir), &dir.join("created-20260802-000024.log"));
        let logs: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".log"))
            .collect();
        assert_eq!(logs.len(), KEEP_LOGS);
        // The oldest went, the newest stayed.
        assert!(!logs.iter().any(|n| n.contains("000000")));
        assert!(logs.iter().any(|n| n.contains("000024")));
        // A non-log file is left alone.
        assert!(dir.join("notalog.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pruning_never_unlinks_the_log_this_run_is_writing() {
        let dir = std::env::temp_dir().join(format!("paddock-log-{}", util::unique_token()));
        fs::create_dir_all(&dir).unwrap();
        for i in 0..24 {
            fs::write(dir.join(format!("opened-20260808-{i:06}.log")), b"x").unwrap();
        }
        let live = dir.join("manual-setup-20260809-120000.log");
        fs::write(&live, b"x").unwrap();
        prune_logs(&logs_in(&dir), &live);
        assert!(live.exists(), "the log being written was pruned");
        assert!(!dir.join("opened-20260808-000000.log").exists());
        assert!(dir.join("opened-20260808-000023.log").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_latest_log_is_the_newest_stamp_not_the_greatest_name() {
        let dir = std::env::temp_dir().join(format!("paddock-log-{}", util::unique_token()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("removed-20260808-090000.log"), b"x").unwrap();
        fs::write(dir.join("manual-setup-20260809-120000.log"), b"x").unwrap();
        assert_eq!(
            logs_in(&dir).pop().unwrap().file_name().unwrap(),
            "manual-setup-20260809-120000.log"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A hook that fails is told where to look, so the path in that sentence has
    /// to be a file that exists.
    #[test]
    fn a_log_that_could_not_be_opened_is_never_advertised() {
        let dir = std::env::temp_dir().join(format!("paddock-noopen-{}", util::unique_token()));
        let rt = Runtime::for_test(&dir);

        let ok = Reporter::open(&rt, "an_id", "created", None);
        assert!(ok.log_path().is_some());
        assert!(ok.log_hint().contains(".log"));

        // The directory is creatable and a file inside it is not: every
        // filesystem paddock runs on caps one name at 255 bytes.
        let unopenable = Reporter::open(&rt, "an_id", &"e".repeat(300), None);
        assert!(
            unopenable.log_path().is_none(),
            "advertised a log that was never opened"
        );
        let hint = unopenable.log_hint();
        assert!(!hint.is_empty(), "a notification embeds this line");
        assert!(!hint.contains(".log"), "{hint}");
        // Which failure it names is the whole content of the sentence. Nothing
        // was opened here, exactly as for a silent reporter, so the two must
        // read the same; the other sentence — a log that opened and then
        // stopped accepting writes — sends someone whose logs directory is
        // root-owned off to check a disk that is not full.
        assert_eq!(hint, Reporter::silent().log_hint(), "{hint}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// A run whose own log never opened has nothing in the directory to keep and
    /// no business counting it down. `prune_logs` spares this run's live log by
    /// path, and a path nothing was ever written to matches no file there — so
    /// reclaiming here would delete on behalf of a log that does not exist.
    #[test]
    fn a_run_that_could_not_open_its_log_reclaims_nothing() {
        let dir = std::env::temp_dir().join(format!("paddock-noreclaim-{}", util::unique_token()));
        let rt = Runtime::for_test(&dir);
        let logs = rt.logs_dir().join("an_id");
        fs::create_dir_all(&logs).unwrap();
        for i in 0..(KEEP_LOGS + 5) {
            fs::write(
                logs.join(format!("created-2026080{}-{:06}.log", i / 10, i)),
                b"x",
            )
            .unwrap();
        }
        let before = fs::read_dir(&logs).unwrap().count();

        let unopenable = Reporter::open(&rt, "an_id", &"e".repeat(300), None);
        assert!(unopenable.log_path().is_none());
        assert_eq!(
            fs::read_dir(&logs).unwrap().count(),
            before,
            "a run with no log of its own pruned the directory anyway"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The hook that fills the disk is the hook whose log a human most needs,
    /// and it is the log the disk stopped accepting. Advertising it anyway is
    /// the same contradiction as naming a log that never opened, one write
    /// later.
    #[test]
    fn a_log_that_stopped_accepting_writes_is_not_advertised() {
        let dir = std::env::temp_dir().join(format!("paddock-enospc-{}", util::unique_token()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("created-20260809-120000.log");
        fs::write(&p, b"").unwrap();

        // A read-only descriptor fails every write with EBADF, which is a full
        // disk's ENOSPC as far as this sink can tell: the open succeeded and
        // the bytes do not land.
        let mut r = Reporter {
            sink: Arc::new(Mutex::new(Sink {
                file: Some(File::open(&p).unwrap()),
                ..Sink::default()
            })),
            path: Some(p.clone()),
            client: None,
            workspace_id: None,
            echo: false,
        };
        assert!(r.log_path().is_some(), "the log opened");
        assert!(r.log_hint().contains(".log"));

        r.error("setup failed");

        assert!(
            r.log_path().is_none(),
            "advertised a log the ERROR line never reached"
        );
        let hint = r.log_hint();
        assert!(!hint.contains(".log"), "{hint}");
        assert!(!hint.is_empty(), "a notification embeds this line");
        // The file is on disk and `paddock.logs` will list it, so "no log could
        // be opened" would be its own contradiction.
        assert_ne!(hint, Reporter::silent().log_hint(), "{hint}");

        let _ = fs::remove_dir_all(&dir);
    }

    /// SPEC §6 hands a hook the log file itself, so a dev server the hook
    /// backgrounded is still appending to the log of the run that started it
    /// twenty events later. Unlinking that log sends everything the server says
    /// from then on to an inode nothing can open — not `paddock.logs`, not
    /// `du`, not the user — until the process exits.
    #[test]
    #[cfg(unix)]
    fn pruning_spares_a_log_something_is_still_writing_to() {
        let dir = std::env::temp_dir().join(format!("paddock-held-{}", util::unique_token()));
        fs::create_dir_all(&dir).unwrap();
        for i in 0..25 {
            let p = dir.join(format!("created-20260808-{i:06}.log"));
            fs::write(&p, b"x").unwrap();
            // Every run here finished an hour ago, which is what a log nothing
            // holds any more looks like.
            backdate(&p, 3600);
        }

        // …except this one, whose descendant is still ticking.
        let held = dir.join("created-20260808-000001.log");
        OpenOptions::new()
            .append(true)
            .open(&held)
            .unwrap()
            .write_all(b"tick\n")
            .unwrap();

        prune_logs(&logs_in(&dir), &dir.join("created-20260808-000024.log"));

        assert!(
            held.exists(),
            "unlinked a log a live descendant is still writing to"
        );
        assert!(!dir.join("created-20260808-000000.log").exists());
        assert!(!dir.join("created-20260808-000002.log").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A hook's descendant keeps the log open for its whole life (SPEC §6), so
    /// the file grows with paddock long gone and SPEC §9's count of files never
    /// looks at how big any of them is.
    #[test]
    fn a_log_that_outgrew_the_cap_is_emptied_and_its_writer_carries_on() {
        let state = std::env::temp_dir().join(format!("paddock-cap-{}", util::unique_token()));
        let dir = state.join("logs").join("an_id");
        fs::create_dir_all(&dir).unwrap();
        let fat = dir.join("created-20260808-090000.log");
        // Sparse: the cap reads `metadata().len()`, and writing four real
        // megabytes would only slow the suite down.
        File::create(&fat)
            .unwrap()
            .set_len(MAX_LOG_BYTES + 1)
            .unwrap();
        // The descendant's descriptor, held exactly as `hook_output` handed it
        // out: on the file, in append mode, from a run that has since exited.
        let mut descendant = OpenOptions::new().append(true).open(&fat).unwrap();

        let rt = Runtime::for_test(&state);
        let _rep = Reporter::open(&rt, "an_id", "opened", None);

        descendant.write_all(b"still-running\n").unwrap();
        assert!(fat.exists(), "emptying it must not mean unlinking it");
        let len = fs::metadata(&fat).unwrap().len();
        assert!(len < MAX_LOG_BYTES, "{len} bytes survived the cap");
        let body = fs::read_to_string(&fat).unwrap();
        assert!(body.contains("emptied this log"), "{body}");
        assert!(
            body.ends_with("still-running\n"),
            "the descendant's output stopped reaching the log: {body}"
        );

        let _ = fs::remove_dir_all(&state);
    }

    /// `echo x > /dev/stdout` and `… | tee /dev/stdout` are ordinary things for
    /// a hook to write, and on Linux they re-open fd 1 by name — which SPEC §6
    /// makes this log — with `O_TRUNC`. What that discards is every line
    /// written so far, including the ERROR the failure notification is about to
    /// point at, and what is left reads as a whole log of a shorter run.
    #[test]
    #[cfg(unix)]
    fn the_log_cannot_be_re_opened_for_writing_by_name() {
        // Root's DAC bypass makes every mode writable, so there is nothing to
        // observe; the exposure is documented on `LOG_MODE`.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let state = std::env::temp_dir().join(format!("paddock-mode-{}", util::unique_token()));
        let rt = Runtime::for_test(&state);
        let mut rep = Reporter::open(&rt, "an_id", "created", None);
        rep.line("running setup");
        let p = rep.log_path().expect("a log was opened").to_path_buf();

        let reopened = OpenOptions::new().write(true).truncate(true).open(&p);
        assert!(
            reopened.is_err(),
            "the log can be truncated by anything that opens its name"
        );

        // The descriptor the hook inherits was checked when paddock opened it,
        // so the mode costs the hook nothing.
        let mut handed_out = rep
            .sink
            .lock()
            .unwrap()
            .dup()
            .expect("a descriptor for the hook");
        handed_out.write_all(b"hook output\n").unwrap();

        let body = fs::read_to_string(&p).unwrap();
        assert!(body.contains("running setup"), "{body}");
        assert!(body.contains("hook output"), "{body}");
        let _ = fs::remove_dir_all(&state);
    }

    /// Two events for one worktree inside the same second share a stamp and so
    /// share a log name. The second must not be locked out of its own log by
    /// the mode the first left on it: that run would send its hook's output to
    /// `/dev/null` and report that no log could be opened.
    #[test]
    fn a_second_event_in_the_same_second_opens_the_log_the_first_hardened() {
        let dir = std::env::temp_dir().join(format!("paddock-reopen-{}", util::unique_token()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("created-20260809-120000.log");

        let mut first = open_log(&p).expect("the first event's log");
        first.write_all(b"first\n").unwrap();
        let mut second = open_log(&p).expect("the second event was locked out of its own log");
        second.write_all(b"second\n").unwrap();

        let body = fs::read_to_string(&p).unwrap();
        assert!(body.contains("first") && body.contains("second"), "{body}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `utimes`, so a log can be given the mtime of a run that finished long
    /// ago without the test sleeping through it.
    #[cfg(unix)]
    fn backdate(path: &Path, secs_ago: i64) {
        use std::os::unix::ffi::OsStrExt as _;
        let t = libc::timeval {
            tv_sec: util::unix_secs() as libc::time_t - secs_ago as libc::time_t,
            tv_usec: 0,
        };
        let times = [t, t];
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::utimes(c.as_ptr(), times.as_ptr()) }, 0);
    }

    #[test]
    fn a_silent_reporter_writes_nothing_anywhere() {
        let mut r = Reporter::silent();
        r.line("hello");
        r.warn("careful");
        r.token("3110-3119");
        assert!(r.log_path().is_none());
    }

    #[test]
    fn every_line_of_a_message_is_timestamped() {
        let dir = std::env::temp_dir().join(format!("paddock-sink-{}", util::unique_token()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.log");
        let mut s = Sink {
            file: Some(File::create(&p).unwrap()),
            ..Sink::default()
        };
        s.write_line("INFO", "two\nlines");
        let body = fs::read_to_string(&p).unwrap();
        assert_eq!(body.lines().count(), 2);
        assert!(body.contains("INFO two"));
        assert!(body.contains("INFO lines"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The hook writes into this same file through its own descriptor, so a
    /// message that reaches it in more than one `write` can be split down the
    /// middle by the hook's output and neither line survives.
    #[test]
    #[cfg(unix)]
    fn a_message_reaches_the_log_in_a_single_write() {
        use std::os::unix::io::{FromRawFd as _, IntoRawFd as _};
        use std::os::unix::net::UnixDatagram;

        // A datagram socket preserves write boundaries, which is what makes the
        // syscall count observable at all: one datagram is one `write`.
        let (tx, rx) = UnixDatagram::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let mut s = Sink {
            file: Some(unsafe { File::from_raw_fd(tx.into_raw_fd()) }),
            ..Sink::default()
        };

        s.write_line("INFO", "two\nlines");
        let mut buf = [0u8; 4096];
        let mut writes = Vec::new();
        while let Ok(n) = rx.recv(&mut buf) {
            writes.push(String::from_utf8_lossy(&buf[..n]).to_string());
        }
        assert_eq!(writes.len(), 1, "torn into {writes:?}");
        assert_eq!(writes[0].lines().count(), 2);
    }
}
