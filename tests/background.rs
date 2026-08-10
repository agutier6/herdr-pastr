//! SPEC §6: a setup hook may background a dev server, and paddock exiting must
//! not take it down.
//!
//! This cannot be tested in-process. The hook's descendant dies — or does not —
//! at the moment paddock's own descriptors close, which is `process::exit` in
//! `main`, so the test needs a real paddock-shaped process that runs one hook
//! and leaves.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

const PROBE: &str = env!("CARGO_BIN_EXE_paddock-hook-probe");

#[test]
fn what_a_hook_backgrounds_outlives_the_process_that_ran_the_hook() {
    let root = std::env::temp_dir().join(format!(
        "paddock-bg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let state = root.join("state");
    let pidfile = root.join("child.pid");

    // The descendant has to *write*, because that is when a pipe with no reader
    // left kills it. A `sleep` would survive either way and prove nothing.
    let hook = root.join("setup.sh");
    fs::write(
        &hook,
        "#!/bin/sh\n( while : ; do echo tick; sleep 0.2; done ) &\necho $! > \"$PIDFILE\"\n\
         echo hook-ran\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let out = Command::new(PROBE)
        .arg("an_id")
        .arg(&hook)
        .arg("30000")
        .env("HERDR_PLUGIN_STATE_DIR", &state)
        // A path that does not exist, so the reporter can never reach a real
        // herdr socket on the machine running the tests.
        .env("HERDR_SOCKET_PATH", root.join("nosuch.sock"))
        .env("PIDFILE", &pidfile)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawning the hook probe");
    assert!(
        out.status.success(),
        "the probe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let log = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_string());
    let pid: i32 = fs::read_to_string(&pidfile)
        .expect("the hook recorded what it backgrounded")
        .trim()
        .parse()
        .expect("a numeric pid");

    let at_exit = fs::metadata(&log).unwrap().len();
    std::thread::sleep(Duration::from_secs(2));

    let alive = paddock::util::is_process_alive(pid);
    let grew = fs::metadata(&log).unwrap().len() > at_exit;
    let body = fs::read_to_string(&log).unwrap_or_default();
    unsafe { libc::kill(pid, libc::SIGKILL) };

    assert!(
        alive,
        "the process the hook backgrounded died when paddock exited"
    );
    assert!(
        grew,
        "the descendant is alive but its output stopped reaching the log"
    );
    assert!(body.contains("hook-ran"), "{body}");

    let _ = fs::remove_dir_all(&root);
}
