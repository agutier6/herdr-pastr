//! Small shared helpers: hashing, time formatting, purely-lexical path
//! normalization, atomic file writes, and process liveness.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::error::{Context as _, Result};

/// Lowercase hex sha256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    let mut s = String::with_capacity(out.len() * 2);
    for b in out {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Seconds since the Unix epoch, saturating at 0 for clocks before it.
pub fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// `2026-08-08T11:48:00Z`, without pulling in a date library.
pub fn iso8601(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

pub fn now_iso8601() -> String {
    iso8601(unix_secs())
}

/// `20260808-114800`, for log filenames that sort chronologically.
pub fn compact_stamp(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(secs);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// Howard Hinnant's civil-from-days, which is exact for all dates we care about.
fn civil_from_unix(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, mi, s) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, h, mi, s)
}

/// Reduce a name to something safe in a Docker volume name or a filename.
/// Runs of unacceptable bytes collapse to a single `_`.
pub fn sanitize_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_sep = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_sep && !out.is_empty() {
                out.push('_');
            }
            pending_sep = false;
            out.push(c.to_ascii_lowercase());
        } else {
            pending_sep = true;
        }
    }
    if out.is_empty() {
        out.push_str("repo");
    }
    out
}

/// Normalize a path without touching the filesystem: collapse `.`, resolve `..`
/// lexically, and drop redundant separators. Symlinks are deliberately *not*
/// followed — SPEC §5.3 needs a key derivable when the directory is already
/// gone, and `fs::canonicalize` cannot provide one.
pub fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                // Pop a real directory name…
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // …but `/..` is `/`, since the root has no parent…
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                // …and a leading `..` in a relative path has to be preserved,
                // because there is nothing here to resolve it against.
                _ => out.push(".."),
            },
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Write `contents` to `path` durably: temp file in the same directory, fsync,
/// then rename. `rename` is atomic only within one filesystem, which is why the
/// temp file is a sibling rather than living in `/tmp`.
pub fn write_atomic(path: &Path, contents: &[u8], mode: Option<u32>) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).ctx(format!("creating {}", dir.display()))?;

    let tmp = dir.join(format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "paddock".into()),
        std::process::id(),
        unix_millis()
    ));

    {
        let mut f = fs::File::create(&tmp).ctx(format!("creating {}", tmp.display()))?;
        if let Some(m) = mode {
            set_mode(&f, m).ctx(format!("securing {}", tmp.display()))?;
        }
        f.write_all(contents)
            .ctx(format!("writing {}", tmp.display()))?;
        f.sync_all().ctx(format!("syncing {}", tmp.display()))?;
    }

    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(crate::err!("renaming into {}: {e}", path.display()))
        }
    }
}

#[cfg(unix)]
fn set_mode(f: &fs::File, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    f.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_f: &fs::File, _mode: u32) -> Result<()> {
    Ok(())
}

/// `kill(pid, 0)`: true unless the process is definitively gone (`ESRCH`).
/// `EPERM` means it exists and belongs to someone else, which still counts as
/// alive — SPEC §5.3 breaks a worktree lock only when the holder is *dead*, and
/// guessing wrong there breaks a live 15-minute setup hook.
pub fn is_process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// A short token for lock ownership (SPEC §5.3).
///
/// Across processes the pid separates them. *Within* a process neither the pid,
/// the millisecond clock, nor the address of a stack local distinguishes two
/// calls — all three can repeat — so the counter is what actually makes this
/// unique, and it is not decoration: SPEC §5.3's guard deletes a lock only when
/// the token reads back as its own, and two identical tokens would let one
/// guard delete another's lock.
pub fn unique_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let stack = 0u8;
    let addr = &stack as *const u8 as usize;
    sha256_hex(format!("{}-{}-{addr}-{n}", std::process::id(), unix_millis()).as_bytes())[..16]
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_matches_known_instants() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_754_653_680), "2025-08-08T11:48:00Z");
        assert_eq!(iso8601(1_786_189_680), "2026-08-08T11:48:00Z");
    }

    #[test]
    fn compact_stamp_sorts_chronologically() {
        let a = compact_stamp(1_786_189_680);
        let b = compact_stamp(1_786_189_681);
        assert!(a < b, "{a} !< {b}");
        assert_eq!(a, "20260808-114800");
    }

    #[test]
    fn sanitize_collapses_runs_and_lowercases() {
        assert_eq!(sanitize_name("reporting-platform"), "reporting_platform");
        assert_eq!(sanitize_name("Artu.AI//repo"), "artu_ai_repo");
        assert_eq!(sanitize_name("!!!"), "repo");
        assert_eq!(sanitize_name("--lead"), "lead");
    }

    #[test]
    fn lexical_normalize_does_not_touch_the_filesystem() {
        assert_eq!(
            lexical_normalize(Path::new("/a/./b/../c//d/")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(lexical_normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(lexical_normalize(Path::new("../x")), PathBuf::from("../x"));
        assert_eq!(lexical_normalize(Path::new("")), PathBuf::from("."));
    }

    #[test]
    fn write_atomic_sets_mode_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("paddock-util-{}", unique_token()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("env.sh");
        write_atomic(&target, b"export A=1\n", Some(0o600)).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"export A=1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let m = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(m, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "env.sh")
            .collect();
        assert!(leftovers.is_empty(), "left temp files: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_never_repeat_within_a_process() {
        // Three calls in a row used to collide: same pid, same millisecond, and
        // the same stack address for the local they hashed.
        let tokens: std::collections::BTreeSet<String> =
            (0..1000).map(|_| unique_token()).collect();
        assert_eq!(tokens.len(), 1000);
        assert!(tokens.iter().all(|t| t.len() == 16));
    }

    #[test]
    fn liveness_reports_self_alive_and_reaped_child_dead() {
        assert!(is_process_alive(std::process::id() as i32));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert!(!is_process_alive(pid));
        assert!(!is_process_alive(0));
    }
}
