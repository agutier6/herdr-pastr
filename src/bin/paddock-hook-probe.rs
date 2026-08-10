//! A fixed-argv harness for the "what a hook backgrounds outlives paddock"
//! test, and nothing else.
//!
//! The property only exists once paddock is gone: a plugin command runs a hook
//! and exits, and whatever the hook left running keeps whatever it inherited on
//! fd 1 and 2. A test inside the library process cannot observe that, because
//! the library process does not exit. So the test drives this instead — open a
//! reporter, run one hook, print the log path, exit — and then asks whether the
//! descendant is still alive.
//!
//! ```text
//! paddock-hook-probe <id> <hook_path> <timeout_ms>
//! ```
//!
//! The state directory comes from `HERDR_PLUGIN_STATE_DIR` exactly as it does
//! under Herdr, so the reporter and its log are the real ones.

use std::path::PathBuf;
use std::process::ExitCode;

use paddock::ctx::Runtime;
use paddock::launcher;
use paddock::report::Reporter;

const USAGE: &str = "usage: paddock-hook-probe <id> <hook_path> <timeout_ms>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 3 {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let hook = PathBuf::from(&args[1]);
    let Ok(timeout_ms) = args[2].parse::<u64>() else {
        eprintln!("paddock-hook-probe: non-numeric timeout\n{USAGE}");
        return ExitCode::from(2);
    };

    let rt = Runtime::from_env();
    let mut rep = Reporter::open(&rt, &args[0], "created", None);
    match rep.log_path() {
        Some(p) => println!("{}", p.display()),
        None => {
            eprintln!("paddock-hook-probe: no log was opened");
            return ExitCode::FAILURE;
        }
    }

    let cwd = hook.parent().unwrap_or(&hook).to_path_buf();
    let vars = indexmap::IndexMap::new();
    let code = match launcher::run_hook_with(&hook, &cwd, &vars, timeout_ms, &mut rep) {
        Ok(o) if o.ok() => 0,
        Ok(o) => {
            eprintln!("paddock-hook-probe: hook {}", o.describe());
            1
        }
        Err(e) => {
            eprintln!("paddock-hook-probe: {e}");
            1
        }
    };
    // `main` ends the same way, and the exit is the whole point: it closes every
    // descriptor paddock still holds.
    std::process::exit(code);
}
