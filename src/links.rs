//! Links: readiness, guarding, and opening (SPEC §7.5 and §7.6).
//!
//! Two rules carry this module, and both are easy to get subtly wrong:
//!
//! - **Readiness is a `connect`, never a bind.** §5.4's allocation probe binds
//!   `0.0.0.0:P` for the length of each attempt; polling with it would
//!   intermittently make the user's own dev server fail to bind the port paddock
//!   just handed it, and a failed bind means only that *something* holds the
//!   port, not that anything answers on it. Allocation asks "is this free?" and
//!   binds; readiness asks "is this serving?" and connects.
//! - **`[links]` urls are untrusted.** They arrive from a cloned repo's
//!   committed `.paddock.toml`, and `paddock.open` would otherwise hand an
//!   arbitrary string to the operating system's url handler.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::Result;

/// A loopback connect resolves in microseconds; this floor only keeps a
/// pathological network stack from being read as "not serving".
const MIN_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);

/// How long to watch a spawned opener for an early non-zero exit. `open` reports
/// "no application knows how to open this" within a few hundred milliseconds;
/// past this the process has become a browser and is none of paddock's business.
const OPENER_WATCH: Duration = Duration::from_millis(1500);

/// What `paddock.open` does with the link you choose (SPEC §7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenMode {
    /// `open` on macOS; `xdg-open` on Linux only if a display is present.
    #[default]
    Auto,
    /// Always invoke the opener, reporting failure rather than swallowing it.
    System,
    /// Print the url into the pane.
    Print,
    /// The picker still lists links; selecting one does nothing.
    Off,
}

impl OpenMode {
    pub fn parse(s: &str) -> Result<OpenMode> {
        match s {
            "auto" => Ok(OpenMode::Auto),
            "system" => Ok(OpenMode::System),
            "print" => Ok(OpenMode::Print),
            "off" => Ok(OpenMode::Off),
            other => crate::bail!(
                "[links] open must be one of \"auto\", \"system\", \"print\", or \"off\"; got {other:?}"
            ),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            OpenMode::Auto => "auto",
            OpenMode::System => "system",
            OpenMode::Print => "print",
            OpenMode::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenOutcome {
    /// Handed to the named platform opener.
    Opened(&'static str),
    /// Written to stdout for the user to click or copy.
    Printed,
    /// `[links] open = "off"`.
    Disabled,
}

/// The character half of [`guard_url`] alone, for a url *template* whose
/// `$VAR`s are still unresolved: the scheme cannot be judged until §4.3 has
/// composed the url, but a control character or a bidi override in the template
/// is already fatal and should be reported against the line that contains it.
pub fn guard_url_chars(url: &str) -> Result<()> {
    for c in url.chars() {
        // Checked over the whole string, before anything else: a destination the
        // display would sanitize must never open as different bytes, otherwise a
        // link rendered as `https://safe.example` opens elsewhere.
        if is_bidi_control(c) {
            crate::bail!(
                "link url {url:?} contains the bidirectional override U+{:04X}; a url must open as exactly what it displays",
                c as u32
            );
        }
        if c.is_control() {
            crate::bail!(
                "link url {url:?} contains the control character U+{:04X}",
                c as u32
            );
        }
    }
    Ok(())
}

/// SPEC §7.6's guard, run at open time as well as at validation time because
/// §4.3's interpolation can compose a url from parts.
pub fn guard_url(url: &str) -> Result<()> {
    if url.is_empty() {
        crate::bail!("link url is empty");
    }
    guard_url_chars(url)?;
    match ["http://", "https://"]
        .iter()
        .find_map(|p| strip_prefix_ci(url, p))
    {
        Some(rest) if !rest.is_empty() => Ok(()),
        Some(_) => crate::bail!("link url {url:?} has nothing after the scheme"),
        None => crate::bail!(
            "link url {url:?} must start with http:// or https://; paddock hands no other scheme to the system url handler"
        ),
    }
}

/// SPEC §7.7. The host reaches a command line a human is invited to paste, and
/// `[remote]` may be set in the *committed* file, so this is an allowlist: a
/// denylist of shell metacharacters is a guess about every shell.
pub fn guard_ssh_host(host: &str) -> Result<()> {
    if host.is_empty() {
        crate::bail!("[remote] host is empty");
    }
    for c in host.chars() {
        let offence = if c.is_control() {
            Some(format!("the control character U+{:04X}", c as u32))
        } else if c.is_whitespace() {
            Some("whitespace".to_string())
        } else if !is_ssh_target_char(c) {
            Some(format!("{c:?}"))
        } else {
            None
        };
        if let Some(offence) = offence {
            crate::bail!(
                "[remote] host {host:?} contains {offence}; paddock emits it inside an ssh command line \
                 a human is invited to paste, so whitespace, shell metacharacters, and control \
                 characters are refused"
            );
        }
    }
    Ok(())
}

/// SPEC §7.5 readiness: does anything *accept a connection* on this port?
///
/// Emphatically not §5.4's bind probe run in reverse — see the module note.
pub fn is_serving(port: u16, connect_timeout: Duration) -> bool {
    let t = connect_timeout.max(Duration::from_millis(1));
    // IPv4 loopback first, because that is what almost everything binds and it
    // is the answer in one attempt. But `localhost` resolves to `::1` first on
    // a good many systems, and some Node and uvicorn configurations bind only
    // that — a server genuinely listening on the port, which a v4-only probe
    // calls dead and whose link would then never be announced. SPEC §13 defers
    // IPv6 for the *bind* probe, where the tradeoff is different: guessing
    // wrong there hands out a busy port, while guessing wrong here only costs a
    // banner.
    for addr in [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)),
    ] {
        if TcpStream::connect_timeout(&addr, t).is_ok() {
            return true;
        }
    }
    false
}

/// Poll [`is_serving`] until it answers yes or the budget runs out. Always makes
/// at least one attempt, so a zero timeout is a single probe rather than a
/// guaranteed `false`.
pub fn wait_serving(port: u16, overall_timeout: Duration, interval: Duration) -> bool {
    let deadline = Instant::now() + overall_timeout;
    loop {
        if is_serving(port, interval.max(MIN_CONNECT_TIMEOUT)) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(interval.min(remaining));
    }
}

pub fn open_url(url: &str, mode: OpenMode) -> Result<OpenOutcome> {
    open_url_with(url, mode, &spawn_opener)
}

/// The test seam: everything [`open_url`] decides, with the actual spawn
/// injected so the suite never launches a browser.
fn open_url_with(
    url: &str,
    mode: OpenMode,
    spawn: &dyn Fn(&str, &str) -> io::Result<()>,
) -> Result<OpenOutcome> {
    open_url_on(url, mode, host(), spawn)
}

fn open_url_on(
    url: &str,
    mode: OpenMode,
    host: Host,
    spawn: &dyn Fn(&str, &str) -> io::Result<()>,
) -> Result<OpenOutcome> {
    // "off" is defined as doing nothing, so it neither guards nor prints.
    if mode == OpenMode::Off {
        return Ok(OpenOutcome::Disabled);
    }
    guard_url(url)?;

    let wants_opener = match mode {
        OpenMode::System => true,
        // `"auto"` turns on a display being present, never on an installed
        // binary: a headless Linux server that happens to have `xdg-open` must
        // still print.
        OpenMode::Auto => host.gui,
        OpenMode::Print | OpenMode::Off => false,
    };
    if !wants_opener {
        println!("{url}");
        return Ok(OpenOutcome::Printed);
    }

    // The platform picks the opener; PATH only confirms it is there. Reaching
    // for the *other* platform's binary would contradict §7.6's table.
    let Some(prog) = host.opener else {
        eprintln!("paddock: no url opener is defined for this platform; printing the url instead");
        println!("{url}");
        return Ok(OpenOutcome::Printed);
    };

    match spawn(prog, url) {
        Ok(()) => Ok(OpenOutcome::Opened(prog)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!("paddock: {prog} is not on PATH; printing the url instead");
            println!("{url}");
            Ok(OpenOutcome::Printed)
        }
        // A failing opener is reported, never swallowed (SPEC §10).
        Err(e) => crate::bail!("{prog} failed to open {url}: {e}"),
    }
}

/// What the *platform* offers, resolved into data so both branches are testable
/// from either platform.
#[derive(Debug, Clone, Copy)]
struct Host {
    opener: Option<&'static str>,
    gui: bool,
}

fn host() -> Host {
    // `cfg!` rather than `#[cfg]` so every branch keeps compiling everywhere.
    if cfg!(target_os = "macos") {
        Host {
            opener: Some("open"),
            gui: true,
        }
    } else if cfg!(target_os = "linux") {
        Host {
            opener: Some("xdg-open"),
            gui: gui_available(),
        }
    } else {
        Host {
            opener: None,
            gui: false,
        }
    }
}

fn gui_available() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

fn spawn_opener(prog: &str, url: &str) -> io::Result<()> {
    let mut child = Command::new(prog)
        .arg(url)
        .stdin(Stdio::null())
        // stdout is the pane's banner surface; stderr is left inherited so the
        // opener's own complaint reaches the user.
        .stdout(Stdio::null())
        .spawn()?;

    let deadline = Instant::now() + OPENER_WATCH;
    loop {
        match child.try_wait()? {
            Some(st) if st.success() => return Ok(()),
            Some(st) => return Err(io::Error::other(format!("exited with {st}"))),
            // Still running past the watch window: it has become the browser.
            // Leaving it unreaped is fine — paddock exits moments later.
            None if Instant::now() >= deadline => return Ok(()),
            None => thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// The Unicode `Bidi_Control` set. SPEC §7.6 names U+202A..U+202E, U+2066..U+2069,
/// U+200E and U+200F as the minimum; U+061C is the same class and rejected for
/// the same reason.
fn is_bidi_control(c: char) -> bool {
    matches!(c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

fn is_ssh_target_char(c: char) -> bool {
    // Brackets are in because `[2001:db8::1]` is a legitimate target; `%` is in
    // for IPv6 zone ids. Everything a shell would look at twice is out.
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '@' | ':' | '[' | ']' | '%')
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let b = s.as_bytes();
    // The prefix is ASCII, so a byte-wise match lands on a char boundary.
    if b.len() >= prefix.len() && b[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes()) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A port nothing is using *right now*. The suite runs in parallel and
    /// several tests ask the kernel for an ephemeral port, so the one handed
    /// back here can be claimed by another test a moment later — every test
    /// below therefore retries on a fresh port rather than trusting this one to
    /// stay quiet. `ATTEMPTS` bounds that so a genuine failure still fails.
    fn free_port() -> u16 {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        l.local_addr().unwrap().port()
    }

    const ATTEMPTS: usize = 5;

    #[test]
    fn readiness_is_false_while_nothing_listens_and_true_once_something_does() {
        for _ in 0..ATTEMPTS {
            let port = free_port();
            if is_serving(port, Duration::from_millis(200)) {
                continue; // someone else took it between the bind and here
            }
            let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) else {
                continue;
            };
            // Readiness never has to accept: the kernel completes the handshake
            // from the backlog, which is what "the service answers" means here.
            assert!(is_serving(port, Duration::from_millis(200)));
            drop(listener);
            return;
        }
        panic!("no port stayed quiet long enough to run this test");
    }

    #[test]
    fn wait_serving_gives_up_and_succeeds_on_the_two_ends_it_has() {
        for _ in 0..ATTEMPTS {
            let port = free_port();
            let started = Instant::now();
            if wait_serving(port, Duration::from_millis(120), Duration::from_millis(10)) {
                continue; // something is listening there; not this test's port
            }
            assert!(started.elapsed() >= Duration::from_millis(100));

            let Ok(_l) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) else {
                continue;
            };
            assert!(wait_serving(
                port,
                Duration::from_millis(500),
                Duration::from_millis(10)
            ));
            return;
        }
        panic!("no port stayed quiet long enough to run this test");
    }

    /// The test that pins the design. A bind-based readiness check holds
    /// `0.0.0.0:P` for the length of each attempt, so a concurrent bind of
    /// `127.0.0.1:P` would fail with `EADDRINUSE` — which is precisely how a
    /// user's dev server dies when the plugin meant to watch it polls wrong.
    /// `localhost` resolves to `::1` first on plenty of systems, and some
    /// servers bind only that. A v4-only probe calls them dead and their link
    /// is never announced.
    #[test]
    fn readiness_sees_a_server_listening_only_on_ipv6_loopback() {
        let Ok(held) = std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)) else {
            eprintln!("skipping: no IPv6 loopback on this machine");
            return;
        };
        let port = held.local_addr().unwrap().port();
        assert!(
            is_serving(port, Duration::from_millis(300)),
            "a listener on [::1]:{port} was reported as not serving"
        );
        drop(held);
    }

    #[test]
    fn readiness_leaves_the_port_bindable_throughout() {
        // Exactly one bind per attempt, on a port nothing has ever listened on,
        // so the poller can only ever see ECONNREFUSED.
        //
        // An earlier version of this test bound and dropped a listener in a
        // loop while polling, and was flaky rather than wrong: the poller's own
        // connects were accepted by that listener, and closing it left a child
        // socket on `127.0.0.1:P` briefly in a closing state, which refuses a
        // rebind even with `SO_REUSEADDR`. The readiness check was innocent and
        // the fixture was manufacturing the failure. Never letting a connection
        // succeed removes the mechanism entirely.
        let mut last = None;
        for _ in 0..ATTEMPTS {
            let port = free_port();
            let stop = Arc::new(AtomicBool::new(false));
            let polling = {
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    // No sleep: a bind-based implementation would then hold the
                    // port essentially continuously, which is what this has to
                    // catch.
                    while !stop.load(Ordering::Relaxed) {
                        let _ = is_serving(port, Duration::from_millis(20));
                    }
                })
            };
            thread::sleep(Duration::from_millis(25));

            let bound = TcpListener::bind((Ipv4Addr::LOCALHOST, port));
            stop.store(true, Ordering::Relaxed);
            polling.join().unwrap();

            match bound {
                Ok(l) => {
                    drop(l);
                    return;
                }
                // Another test in this parallel suite may have taken the port
                // between `free_port` and here, so a single refusal proves
                // nothing; only every attempt failing does.
                Err(e) => last = Some(e),
            }
        }
        panic!(
            "binding 127.0.0.1 failed in all {ATTEMPTS} attempts while readiness polled \
             (last: {}) — readiness must connect, never bind",
            last.expect("at least one attempt")
        );
    }

    #[test]
    fn guard_url_accepts_http_and_https_in_any_case() {
        for ok in [
            "http://localhost:3110",
            "https://localhost:3110/docs?a=1#b",
            "HTTP://Example.com",
            "HtTpS://example.com/x",
            "http://127.0.0.1:8080",
        ] {
            guard_url(ok).unwrap_or_else(|e| panic!("{ok} rejected: {e}"));
        }
    }

    #[test]
    fn guard_url_rejects_every_other_scheme() {
        for bad in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "file:///etc/passwd",
            "ftp://example.com",
            "data:text/html,<script>",
            "example.com",
            "//example.com",
            "",
        ] {
            assert!(guard_url(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn guard_url_rejects_a_bare_scheme() {
        for bad in ["http://", "https://", "HTTPS://"] {
            let e = guard_url(bad).unwrap_err();
            assert!(e.message().contains("nothing after the scheme"), "{e}");
        }
    }

    #[test]
    fn guard_url_rejects_control_characters_and_bidi_overrides() {
        // C0, DEL, and C1 are all control characters; each would let a url print
        // as one thing and open as another.
        for c in [
            '\u{0000}', '\u{0009}', '\u{000A}', '\u{000D}', '\u{001B}', '\u{007F}', '\u{009C}',
        ] {
            let url = format!("https://safe.example{c}evil.example");
            let e = guard_url(&url).unwrap_err();
            assert!(e.message().contains("control character"), "{c:?} -> {e}");
        }
        for c in [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            let url = format!("https://safe.example/{c}moc.live");
            let e = guard_url(&url).unwrap_err();
            assert!(
                e.message().contains("bidirectional override"),
                "{c:?} -> {e}"
            );
        }
    }

    #[test]
    fn guard_url_chars_judges_characters_but_not_the_scheme() {
        // A template still holding `$WEB_PORT` has no judgeable scheme yet, so
        // config validation runs this half and defers the rest to §4.3.
        guard_url_chars("$WEB_URL/docs").unwrap();
        guard_url_chars("http://localhost:$WEB_PORT").unwrap();
        assert!(guard_url("$WEB_URL/docs").is_err());
        assert!(guard_url_chars("https://a\u{202e}b").is_err());
        assert!(guard_url_chars("https://a\u{0}b").is_err());
    }

    #[test]
    fn guard_ssh_host_accepts_plain_targets() {
        for ok in [
            "you@server",
            "server",
            "user@10.0.0.5",
            "[2001:db8::1]",
            "build-01.internal",
            "root@[fe80::1%25en0]",
        ] {
            guard_ssh_host(ok).unwrap_or_else(|e| panic!("{ok} rejected: {e}"));
        }
    }

    #[test]
    fn guard_ssh_host_rejects_anything_a_shell_would_read() {
        for bad in [
            "x; rm -rf ~",
            "`id`",
            "$(id)",
            "a|b",
            "a&b",
            "a>b",
            "a\nb",
            "a b",
            "a\tb",
            "you@server ",
            "~/x",
            "a'b",
            "a\"b",
            "a\\b",
            "a*b",
            "",
        ] {
            assert!(guard_ssh_host(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn open_mode_round_trips_and_names_the_alternatives() {
        for (s, m) in [
            ("auto", OpenMode::Auto),
            ("system", OpenMode::System),
            ("print", OpenMode::Print),
            ("off", OpenMode::Off),
        ] {
            assert_eq!(OpenMode::parse(s).unwrap(), m);
            assert_eq!(m.as_str(), s);
        }
        assert_eq!(OpenMode::default(), OpenMode::Auto);

        let e = OpenMode::parse("browser").unwrap_err();
        assert!(e.message().contains("\"auto\""), "{e}");
        assert!(e.message().contains("browser"), "{e}");
    }

    /// Records what the opener was asked to do, and answers with whatever the
    /// test wants the spawn to have done.
    struct FakeSpawn {
        calls: RefCell<Vec<(String, String)>>,
        result: fn() -> io::Result<()>,
    }

    impl FakeSpawn {
        fn ok() -> FakeSpawn {
            FakeSpawn {
                calls: RefCell::new(Vec::new()),
                result: || Ok(()),
            }
        }
        fn missing() -> FakeSpawn {
            FakeSpawn {
                calls: RefCell::new(Vec::new()),
                result: || Err(io::Error::new(io::ErrorKind::NotFound, "no such file")),
            }
        }
        fn failing() -> FakeSpawn {
            FakeSpawn {
                calls: RefCell::new(Vec::new()),
                result: || Err(io::Error::other("exited with 1")),
            }
        }
        fn call(&self) -> impl Fn(&str, &str) -> io::Result<()> + '_ {
            move |prog, url| {
                self.calls
                    .borrow_mut()
                    .push((prog.to_string(), url.to_string()));
                (self.result)()
            }
        }
        fn calls(&self) -> Vec<(String, String)> {
            self.calls.borrow().clone()
        }
    }

    const MAC: Host = Host {
        opener: Some("open"),
        gui: true,
    };
    const LINUX_GUI: Host = Host {
        opener: Some("xdg-open"),
        gui: true,
    };
    const LINUX_HEADLESS: Host = Host {
        opener: Some("xdg-open"),
        gui: false,
    };
    const NO_OPENER: Host = Host {
        opener: None,
        gui: true,
    };

    #[test]
    fn the_platform_picks_the_opener() {
        let url = "http://localhost:3110";

        let f = FakeSpawn::ok();
        assert_eq!(
            open_url_on(url, OpenMode::Auto, MAC, &f.call()).unwrap(),
            OpenOutcome::Opened("open")
        );
        assert_eq!(f.calls(), vec![("open".to_string(), url.to_string())]);

        let f = FakeSpawn::ok();
        assert_eq!(
            open_url_on(url, OpenMode::Auto, LINUX_GUI, &f.call()).unwrap(),
            OpenOutcome::Opened("xdg-open")
        );
        assert_eq!(f.calls(), vec![("xdg-open".to_string(), url.to_string())]);
    }

    #[test]
    fn auto_on_a_headless_linux_prints_even_though_xdg_open_exists() {
        let f = FakeSpawn::ok();
        assert_eq!(
            open_url_on(
                "http://localhost:3110",
                OpenMode::Auto,
                LINUX_HEADLESS,
                &f.call()
            )
            .unwrap(),
            OpenOutcome::Printed
        );
        assert!(f.calls().is_empty(), "auto must not open without a display");
    }

    #[test]
    fn system_opens_even_without_a_display() {
        let f = FakeSpawn::ok();
        assert_eq!(
            open_url_on(
                "http://localhost:3110",
                OpenMode::System,
                LINUX_HEADLESS,
                &f.call()
            )
            .unwrap(),
            OpenOutcome::Opened("xdg-open")
        );
        assert_eq!(f.calls().len(), 1);
    }

    #[test]
    fn a_missing_opener_falls_back_to_printing() {
        let f = FakeSpawn::missing();
        assert_eq!(
            open_url_on("http://localhost:3110", OpenMode::System, MAC, &f.call()).unwrap(),
            OpenOutcome::Printed
        );
        assert_eq!(f.calls().len(), 1);

        // Same outcome when the platform defines no opener at all — and without
        // reaching for another platform's binary.
        let f = FakeSpawn::ok();
        assert_eq!(
            open_url_on(
                "http://localhost:3110",
                OpenMode::System,
                NO_OPENER,
                &f.call()
            )
            .unwrap(),
            OpenOutcome::Printed
        );
        assert!(f.calls().is_empty());
    }

    #[test]
    fn a_failing_opener_is_reported_never_swallowed() {
        let f = FakeSpawn::failing();
        let e = open_url_on("http://localhost:3110", OpenMode::System, MAC, &f.call()).unwrap_err();
        assert!(e.message().contains("open failed to open"), "{e}");
        assert!(e.message().contains("http://localhost:3110"), "{e}");
    }

    #[test]
    fn print_and_off_never_reach_the_opener() {
        let f = FakeSpawn::ok();
        assert_eq!(
            open_url_on("http://localhost:3110", OpenMode::Print, MAC, &f.call()).unwrap(),
            OpenOutcome::Printed
        );
        assert!(f.calls().is_empty());

        // `off` does nothing at all — including to a url that would not survive
        // the guard, since "selecting one does nothing" is the whole contract.
        let f = FakeSpawn::ok();
        assert_eq!(
            open_url_on("javascript:alert(1)", OpenMode::Off, MAC, &f.call()).unwrap(),
            OpenOutcome::Disabled
        );
        assert!(f.calls().is_empty());
    }

    #[test]
    fn the_guard_runs_before_the_opener_does() {
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "http://a\u{202e}b",
        ] {
            let f = FakeSpawn::ok();
            for mode in [OpenMode::Auto, OpenMode::System, OpenMode::Print] {
                assert!(open_url_on(bad, mode, MAC, &f.call()).is_err(), "{bad:?}");
            }
            assert!(f.calls().is_empty(), "{bad:?} reached the opener");
        }
    }

    #[test]
    fn open_url_uses_the_real_platform_but_still_guards() {
        // The public entrypoint over the real host, exercised only on a url the
        // guard refuses, so the suite never launches a browser.
        assert!(open_url("javascript:alert(1)", OpenMode::System).is_err());
        assert_eq!(
            open_url("http://localhost:3110", OpenMode::Off).unwrap(),
            OpenOutcome::Disabled
        );
        assert_eq!(
            open_url("http://localhost:3110", OpenMode::Print).unwrap(),
            OpenOutcome::Printed
        );
        let f = FakeSpawn::ok();
        assert!(open_url_with("http://localhost:3110", OpenMode::Print, &f.call()).is_ok());
        assert!(f.calls().is_empty());
    }
}
