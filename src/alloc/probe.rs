//! "Is this port free to allocate?" — SPEC §5.4, and nothing else.
//!
//! This probe must never be reused as a readiness check (§7.5): it holds
//! `0.0.0.0:P` for the duration of every attempt, so polling with it would
//! intermittently make the user's own dev server fail to bind the port paddock
//! just handed it. Readiness is a `connect`, and lives elsewhere.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::sync::Mutex;

/// Injected so SPEC §12's exhaustion, reallocation, and overlap cases can run
/// without binding hundreds of real sockets.
pub trait PortProbe {
    fn is_free(&self, port: u16) -> bool;
}

/// The real thing: a wildcard TCP bind with `SO_REUSEADDR` off, read
/// conservatively.
pub struct RealProbe;

impl PortProbe for RealProbe {
    fn is_free(&self, port: u16) -> bool {
        bind_is_available(Ipv4Addr::UNSPECIFIED, port)
    }
}

/// Both halves of SPEC §5.4's rule, either sufficient alone: the address is
/// `0.0.0.0`, so a listener on *any* specific address — a Docker forward, say —
/// makes this bind fail; and `SO_REUSEADDR` is left off, so macOS cannot hand
/// back a specific address beneath a held wildcard.
///
/// **This cannot be written with `std::net::TcpListener::bind`.** SPEC §3.2
/// claims that "`std::net::TcpListener::bind` sets no such flag"; it is wrong.
/// Rust's standard library sets `SO_REUSEADDR` on *every* listener on every
/// non-Windows platform, so a `std`-built probe sits squarely in the matrix row
/// §5.4 marks as the bug — measured, not assumed: the test below holds
/// `0.0.0.0:P` and watches a `std` bind of `127.0.0.1:P` succeed on macOS. Hence
/// the four libc calls, which are the smallest thing that satisfies the rule.
fn bind_is_available(addr: Ipv4Addr, port: u16) -> bool {
    // Port 0 means "assign me one", so a successful bind would say nothing about
    // port 0 and answering `true` would hand out a meaningless block.
    if port == 0 {
        return false;
    }

    // SAFETY: `socket` takes three integer constants and returns a descriptor or
    // -1. Nothing is dereferenced, and the descriptor is closed on every path
    // below that reaches this line successfully.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        // Out of descriptors, or no IPv4 at all: unable to prove the port free,
        // and §5.4 reads anything short of proof as busy.
        return false;
    }

    // SAFETY: an all-zero `sockaddr_in` is a valid one; every field that matters
    // is assigned immediately below.
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_port = port.to_be();
    // `octets()` is already network order, so reading those four bytes as a
    // native `u32` reproduces the required bit pattern without a byte swap.
    sa.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(addr.octets()),
    };
    #[cfg(target_vendor = "apple")]
    {
        sa.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }

    // SAFETY: the pointer is to a live, fully initialised `sockaddr_in`, and the
    // length passed is that type's own `size_of`.
    let rc = unsafe {
        libc::bind(
            fd,
            &sa as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    // SAFETY: `fd` came from `socket` above and is not used again.
    unsafe { libc::close(fd) };

    // EADDRINUSE, EACCES on a privileged port, EADDRNOTAVAIL: every bind error at
    // all counts as busy (§5.4). §4.9's `range.start >= 1024` rule exists because
    // this conservatism cannot distinguish "taken" from "not permitted".
    rc == 0
}

/// A scripted probe. Not `cfg(test)`: `tests/` needs it too, and so does anyone
/// exercising the allocator from outside the crate.
#[derive(Debug, Default)]
pub struct FakeProbe {
    busy: Mutex<BTreeSet<u16>>,
    probed: Mutex<Vec<u16>>,
}

impl FakeProbe {
    pub fn new(busy: impl IntoIterator<Item = u16>) -> Self {
        FakeProbe {
            busy: Mutex::new(busy.into_iter().collect()),
            probed: Mutex::new(Vec::new()),
        }
    }

    pub fn all_free() -> Self {
        FakeProbe::new(Vec::<u16>::new())
    }

    /// `&self` on purpose: a claim borrows the probe immutably, and the case
    /// worth testing is a port going busy *between* two claims.
    pub fn set_busy(&self, port: u16) {
        lock(&self.busy).insert(port);
    }

    /// Every port this probe was asked about, in order, so a test can assert
    /// §5.5's "probes every port in the block, not just the first".
    pub fn probed(&self) -> Vec<u16> {
        lock(&self.probed).clone()
    }
}

impl PortProbe for FakeProbe {
    fn is_free(&self, port: u16) -> bool {
        lock(&self.probed).push(port);
        !lock(&self.busy).contains(&port)
    }
}

/// A poisoned mutex here means some other test already failed; recovering the
/// data beats a second, less informative panic.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, TcpListener, UdpSocket};
    use std::sync::atomic::{AtomicU16, Ordering};

    /// The `SO_REUSEADDR` **on** half of §5.4's matrix. `std` sets the option on
    /// every non-Windows listener, which is what makes it the ready-made wrong
    /// probe — and what makes `RealProbe` unable to use it.
    fn probe_with_reuseaddr_on(addr: Ipv4Addr, port: u16) -> bool {
        TcpListener::bind((addr, port)).is_ok()
    }

    /// An address that is neither the wildcard nor `127.0.0.1`, if the machine
    /// has one we can bind. A UDP `connect` assigns a source address without
    /// sending a packet, which is the cheapest way to learn the primary
    /// interface address; `192.0.2.1` is TEST-NET-1 and is never routed.
    fn specific_addr() -> Option<Ipv4Addr> {
        let via_route = (|| {
            let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
            s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
            match s.local_addr().ok()?.ip() {
                IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
                _ => None,
            }
        })();

        // `127.0.0.2` is a fine fallback on Linux, where all of 127/8 is local;
        // macOS answers EADDRNOTAVAIL, hence the bind test rather than a guess.
        via_route
            .into_iter()
            .chain([Ipv4Addr::new(127, 0, 0, 2)])
            .find(|candidate| TcpListener::bind((*candidate, 0)).is_ok())
    }

    /// A port the probe reports free. Scanning a quiet window beats re-probing a
    /// just-released ephemeral port: every other test in this binary binds port
    /// 0, so the kernel can hand one of them the port under test between the
    /// release and the probe. The window sits below both platforms' ephemeral
    /// ranges and *moves on every call*, so two tests running in parallel cannot
    /// pick the same port. Only a probe that reports everything busy can fail it.
    fn a_free_port() -> u16 {
        let start = WINDOW.fetch_add(200, Ordering::Relaxed);
        (start..start + 200)
            .find(|p| RealProbe.is_free(*p))
            .expect("no free port in a 200-wide window; the probe reports everything busy")
    }

    static WINDOW: AtomicU16 = AtomicU16::new(20_000);

    /// How many ports a test works through before it blames the probe rather
    /// than the machine it is running on.
    ///
    /// `a_free_port` releases its own probe bind before returning the port, so
    /// what it answers is "this was free a moment ago" — and on a developer's
    /// machine a moment is enough for something else to take it. A probe that
    /// genuinely reports a busy port free, or a free port busy, does so on every
    /// candidate, so working through a few of them separates the property under
    /// test from the machine under it.
    const QUIET_ATTEMPTS: usize = 8;

    #[test]
    fn a_wildcard_listener_makes_the_port_busy() {
        let held = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        assert!(
            !RealProbe.is_free(port),
            "held 0.0.0.0:{port} reported free"
        );
    }

    #[test]
    fn an_unheld_port_reports_free() {
        let mut refused = None;
        for _ in 0..QUIET_ATTEMPTS {
            let port = a_free_port();
            match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
                Ok(held) => {
                    assert!(!RealProbe.is_free(port), "and holding it flips the answer");
                    drop(held);
                    return;
                }
                Err(e) => refused = Some((port, e)),
            }
        }
        let (port, e) = refused.expect("the loop body runs at least once");
        panic!("the probe said port {port} was bindable: {e}");
    }

    #[test]
    fn port_zero_is_never_reported_free() {
        assert!(!RealProbe.is_free(0));
    }

    /// The test that pins the address choice: a `127.0.0.1` probe reports this
    /// port free, and would hand out a port Docker is already forwarding.
    #[test]
    fn a_listener_on_a_specific_address_makes_the_wildcard_probe_busy() {
        let Some(addr) = specific_addr() else {
            eprintln!("skipping: no bindable non-loopback address on this machine");
            return;
        };
        let held = TcpListener::bind((addr, 0)).unwrap();
        let port = held.local_addr().unwrap().port();

        assert!(
            !RealProbe.is_free(port),
            "a listener on {addr}:{port} did not make the wildcard probe report busy"
        );
        assert!(
            probe_with_reuseaddr_on(Ipv4Addr::LOCALHOST, port),
            "fixture is not discriminating: 127.0.0.1:{port} was already unbindable, \
             so a loopback probe would have caught this case too"
        );
    }

    /// SPEC §5.4's matrix, asserted row by row so a future OS change in these
    /// semantics surfaces as a failed test rather than a silent regression
    /// (§12). The holder is a `std` listener on `0.0.0.0`, exactly as the
    /// measurement in §5.4 was taken.
    ///
    /// | probe address | probe `SO_REUSEADDR` | macOS       | Linux |
    /// |---------------|----------------------|-------------|-------|
    /// | `127.0.0.1`   | on                   | reports free ← the bug | busy |
    /// | `127.0.0.1`   | off                  | busy        | busy  |
    /// | `0.0.0.0`     | on                   | busy        | busy  |
    /// | `0.0.0.0`     | off                  | busy        | busy  |
    #[test]
    fn the_spec_5_4_matrix_still_holds_on_this_platform() {
        let held = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = held.local_addr().unwrap().port();

        let loopback_on = probe_with_reuseaddr_on(Ipv4Addr::LOCALHOST, port);
        #[cfg(target_vendor = "apple")]
        assert!(
            loopback_on,
            "macOS no longer lets SO_REUSEADDR bind 127.0.0.1 beneath a held wildcard; \
             §5.4's rule may be re-derivable, but do not weaken the probe on this test alone"
        );
        #[cfg(target_os = "linux")]
        assert!(
            !loopback_on,
            "Linux now permits what §5.4 measured as refused in every combination"
        );
        let _ = loopback_on;

        assert!(
            !bind_is_available(Ipv4Addr::LOCALHOST, port),
            "loopback + SO_REUSEADDR off must be busy on both platforms"
        );
        assert!(
            !probe_with_reuseaddr_on(Ipv4Addr::UNSPECIFIED, port),
            "wildcard + SO_REUSEADDR on must be busy on both platforms"
        );
        assert!(
            !RealProbe.is_free(port),
            "wildcard + SO_REUSEADDR off must be busy on both platforms"
        );
        drop(held);

        // Row: nothing held — free under every combination, which is what makes
        // the four assertions above evidence of the listener rather than of a
        // probe that answers "busy" unconditionally. The four run against one
        // port and must agree about it, so the last attempt asserts row by row
        // and names whichever combination disagreed.
        let mut quiet = a_free_port();
        for _ in 1..QUIET_ATTEMPTS {
            if RealProbe.is_free(quiet)
                && bind_is_available(Ipv4Addr::LOCALHOST, quiet)
                && probe_with_reuseaddr_on(Ipv4Addr::UNSPECIFIED, quiet)
                && probe_with_reuseaddr_on(Ipv4Addr::LOCALHOST, quiet)
            {
                return;
            }
            quiet = a_free_port();
        }
        assert!(
            RealProbe.is_free(quiet),
            "wildcard + SO_REUSEADDR off called a quiet port busy"
        );
        assert!(
            bind_is_available(Ipv4Addr::LOCALHOST, quiet),
            "loopback + SO_REUSEADDR off called a quiet port busy"
        );
        assert!(
            probe_with_reuseaddr_on(Ipv4Addr::UNSPECIFIED, quiet),
            "wildcard + SO_REUSEADDR on called a quiet port busy"
        );
        assert!(
            probe_with_reuseaddr_on(Ipv4Addr::LOCALHOST, quiet),
            "loopback + SO_REUSEADDR on called a quiet port busy"
        );
    }

    #[test]
    fn the_fake_records_every_port_it_was_asked_about() {
        let p = FakeProbe::new([3100, 3105]);
        assert!(!p.is_free(3100));
        assert!(p.is_free(3101));
        assert!(!p.is_free(3105));
        assert_eq!(p.probed(), vec![3100, 3101, 3105]);

        p.set_busy(3101);
        assert!(!p.is_free(3101));
        assert_eq!(p.probed(), vec![3100, 3101, 3105, 3101]);

        assert!(FakeProbe::all_free().is_free(1));
    }
}
