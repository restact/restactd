//! `restactd healthcheck` (restact#505): one GET against the address in `RESTACT_PROBE_BIND` when it names one, else `RESTACT_BIND`, with an
//! unspecified address mapped to loopback.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

/// A failed probe: the process exit code (1 unhealthy, 2 a configuration or usage error) and the
/// one line to print.
#[derive(Debug)]
pub(super) struct Failure {
    pub(super) code: u8,
    pub(super) msg: String,
}

fn usage(msg: String) -> Failure {
    Failure { code: 2, msg }
}

/// The addresses to probe for a `var` (`RESTACT_PROBE_BIND` or `RESTACT_BIND`) value, in the order the server's own bind tries
/// them: the value is resolved with `ToSocketAddrs`, like `TcpListener::bind` does, so a host name
/// such as `localhost` yields every address it resolves to. An unspecified address maps to the
/// loopback of its family, an IP literal is kept as given, port 0 (the OS picks a port, so none is
/// knowable) is refused, and so is a value that does not resolve.
fn targets(var: &str, bind: &str) -> Result<Vec<SocketAddr>, Failure> {
    let resolved: Vec<SocketAddr> = bind
        .to_socket_addrs()
        .map_err(|e| usage(format!("{var} {bind:?} does not resolve to an address and port: {e}")))?
        .collect();
    if resolved.is_empty() {
        return Err(usage(format!("{var} {bind:?} resolves to no address")));
    }
    if resolved.iter().any(|a| a.port() == 0) {
        return Err(usage(format!("{var} has port 0, so the port to probe is not known")));
    }
    Ok(resolved
        .into_iter()
        .map(|addr| {
            let ip = match addr.ip() {
                IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
                other => other,
            };
            SocketAddr::new(ip, addr.port())
        })
        .collect())
}

/// What one probe learned.
enum Probe {
    /// No connection could be made (refused, unreachable): try the next address.
    NoConnection(Failure),
    /// A connection was made, so this address decides: healthy, or the failure to report.
    Decided(Result<(), Failure>),
}

/// One GET; healthy only on a 200.
fn probe(addr: SocketAddr, path: &str, timeout: Duration) -> Probe {
    let url = format!("http://{addr}{path}");
    // ureq 3's global timeout covers the whole call, the connect included, so it alone bounds the
    // probe. A 3xx or 4xx/5xx is a response to report, not an error, and the probe never follows
    // a redirect or reads a proxy variable.
    let agent: ureq::Agent = crate::ureq_tls::agent_config()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into();
    let unhealthy = |msg: String| Probe::Decided(Err(Failure { code: 1, msg }));
    match agent.get(&url).call() {
        Ok(resp) if resp.status().as_u16() == 200 => Probe::Decided(Ok(())),
        Ok(resp) => unhealthy(format!("GET {path} answered {}", resp.status().as_u16())),
        Err(ureq::Error::StatusCode(code)) => unhealthy(format!("GET {path} answered {code}")),
        Err(e) if no_connection(&e) => Probe::NoConnection(Failure { code: 1, msg: format!("GET failed: {url}: {e}") }),
        Err(e) => unhealthy(format!("GET failed: {url}: {e}")),
    }
}

/// True when the error means no connection was made (so the next address may be tried).
///
/// ureq 3 reports a connect failure and a later read or write failure as the same `Io` error, so
/// the rule is by kind: an I/O error moves on unless its kind can only arise on a connection that
/// was already made (reset, aborted, broken pipe, unexpected end of stream), which decides the
/// address. That covers every errno a connect can return, including EPERM, EACCES, EAFNOSUPPORT
/// and ENETDOWN. A global timeout is not a connect failure: it spends the whole budget.
fn no_connection(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::ConnectionFailed => true,
        ureq::Error::Io(io) => !matches!(
            io.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

#[cfg(test)]
fn first_connection(
    addrs: Vec<SocketAddr>,
    timeout: Duration,
    try_addr: impl FnMut(SocketAddr, Duration) -> Probe,
) -> Result<(), Failure> {
    let deadline = deadline_after(timeout)?;
    first_connection_by(deadline, addrs, try_addr)
}

/// The instant `timeout` from now; a timeout too large for `Instant` is a usage error.
fn deadline_after(timeout: Duration) -> Result<Instant, Failure> {
    Instant::now().checked_add(timeout).ok_or_else(|| usage("--timeout is too large".into()))
}

/// Try `addrs` in order, all before `deadline`. A failed connection (refused, unreachable,
/// address not available) moves on to the next address; once a connection is made, that address
/// decides the result. With a host name, a different process on one of the addresses can answer
/// in the server's place. No credential is sent, so that is acceptable. The deadline covers the
/// whole probe: each attempt gets what is left, and when none is left the last failure is
/// reported.
fn first_connection_by(
    deadline: Instant,
    addrs: Vec<SocketAddr>,
    mut try_addr: impl FnMut(SocketAddr, Duration) -> Probe,
) -> Result<(), Failure> {
    let mut last = None;
    for addr in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match try_addr(addr, left) {
            Probe::Decided(r) => return r,
            Probe::NoConnection(f) => last = Some(f),
        }
    }
    Err(last.unwrap_or_else(|| Failure { code: 1, msg: "timed out before any address could be tried".into() }))
}

/// Probe `/healthz`, or `/readyz` when `ready`, at the addresses `bind` names.
pub(super) fn run(var: &'static str, bind: &str, ready: bool, timeout: Duration) -> Result<(), Failure> {
    run_with(
        var,
        bind,
        timeout,
        move |b| targets(var, b),
        |addr, left| probe(addr, if ready { "/readyz" } else { "/healthz" }, left),
    )
}

/// `run` with the resolver and the probe injected. The deadline starts before resolution, and the
/// resolution runs on a helper thread so a slow resolver cannot outlast it: one that does not
/// finish in time is exit 1 (the host cannot be told apart from a dead one), a resolver error
/// stays exit 2.
fn run_with(
    var: &str,
    bind: &str,
    timeout: Duration,
    resolve: impl FnOnce(&str) -> Result<Vec<SocketAddr>, Failure> + Send + 'static,
    try_addr: impl FnMut(SocketAddr, Duration) -> Probe,
) -> Result<(), Failure> {
    let deadline = deadline_after(timeout)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = bind.to_string();
    let spawned = std::thread::Builder::new().name("healthcheck-resolve".into()).spawn(move || {
        // A send error means the receiver gave up; nothing to do.
        let _ = tx.send(resolve(&owned));
    });
    if let Err(e) = spawned {
        return Err(Failure { code: 1, msg: format!("could not start the resolver thread: {e}") });
    }
    let addrs = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(r) => r?,
        Err(RecvTimeoutError::Timeout) => {
            return Err(Failure { code: 1, msg: format!("timed out resolving {var} {bind:?}") })
        }
        Err(RecvTimeoutError::Disconnected) => {
            return Err(Failure {
                code: 1,
                msg: format!("the resolver thread for {var} {bind:?} ended without an answer"),
            })
        }
    };
    first_connection_by(deadline, addrs, try_addr)
}

#[cfg(test)]
mod tests {
    use super::{first_connection, run_with, targets, Failure, Probe};
    use std::net::SocketAddr;

    fn strs(bind: &str) -> Vec<String> {
        targets("RESTACT_BIND", bind).unwrap().iter().map(ToString::to_string).collect()
    }

    #[test]
    fn literals_are_kept_unspecified_maps_to_loopback_and_port_zero_is_refused() {
        assert_eq!(strs("0.0.0.0:8080"), ["127.0.0.1:8080"]);
        assert_eq!(strs("[::]:8080"), ["[::1]:8080"]);
        assert_eq!(strs("10.1.2.3:9"), ["10.1.2.3:9"]);
        assert_eq!(targets("RESTACT_BIND", "127.0.0.1:0").err().unwrap().code, 2);
        assert_eq!(targets("RESTACT_BIND", "not-an-address").err().unwrap().code, 2);
        assert_eq!(targets("RESTACT_BIND", "host.invalid:80").err().unwrap().code, 2);
    }

    #[test]
    fn localhost_yields_every_loopback_address_it_resolves_to() {
        let got = targets("RESTACT_BIND", "localhost:8080").unwrap();
        assert!(!got.is_empty());
        let want: Vec<SocketAddr> = std::net::ToSocketAddrs::to_socket_addrs("localhost:8080").unwrap().collect();
        assert_eq!(got, want, "every address localhost resolves to, in resolver order");
    }

    const T: std::time::Duration = std::time::Duration::from_secs(5);

    fn two() -> Vec<SocketAddr> {
        vec!["[::1]:1".parse().unwrap(), "127.0.0.1:1".parse().unwrap()]
    }

    #[test]
    fn a_refused_connection_moves_on_to_the_next_address() {
        let mut seen = 0;
        let r = first_connection(two(), T, |a, _| {
            seen += 1;
            if a.is_ipv6() {
                Probe::NoConnection(Failure { code: 1, msg: "refused".into() })
            } else {
                Probe::Decided(Ok(()))
            }
        });
        assert!(r.is_ok());
        assert_eq!(seen, 2);
    }

    #[test]
    fn an_address_that_connected_decides_even_when_unhealthy() {
        let mut seen = 0;
        let r = first_connection(two(), T, |_, _| {
            seen += 1;
            Probe::Decided(Err(Failure { code: 1, msg: "503".into() }))
        });
        assert_eq!(r.err().unwrap().msg, "503");
        assert_eq!(seen, 1, "no fall through to the second address");
    }

    #[test]
    fn no_connection_anywhere_reports_the_last_failure() {
        let r = first_connection(two(), T, |a, _| Probe::NoConnection(Failure { code: 1, msg: a.to_string() }));
        assert_eq!(r.err().unwrap().msg, "127.0.0.1:1");
    }

    #[test]
    fn the_timeout_bounds_the_whole_probe_not_each_address() {
        use std::time::{Duration, Instant};
        let addrs: Vec<SocketAddr> = (1..=5).map(|p| format!("127.0.0.1:{p}").parse().unwrap()).collect();
        let t0 = Instant::now();
        let mut lefts = Vec::new();
        let r = first_connection(addrs, Duration::from_millis(150), |_, left| {
            lefts.push(left);
            std::thread::sleep(Duration::from_millis(60));
            Probe::NoConnection(Failure { code: 1, msg: "refused".into() })
        });
        assert_eq!(r.err().unwrap().code, 1);
        assert!(lefts.len() < 5, "the deadline stopped the walk: {lefts:?}");
        assert!(lefts.windows(2).all(|w| w[1] < w[0]), "each attempt gets what is left: {lefts:?}");
        assert!(lefts[0] <= Duration::from_millis(150));
        assert!(t0.elapsed() < Duration::from_millis(400), "{:?}", t0.elapsed());
    }

    #[test]
    fn a_slow_resolver_is_cut_at_the_timeout_with_exit_1() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let r = run_with(
            "RESTACT_BIND",
            "slow:1",
            Duration::from_millis(200),
            |_| {
                std::thread::sleep(Duration::from_secs(2));
                Ok(vec![])
            },
            |_, _| Probe::Decided(Ok(())),
        );
        assert_eq!(r.err().unwrap().code, 1);
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
    }

    #[test]
    fn a_resolver_error_is_exit_2() {
        let r = run_with(
            "RESTACT_BIND",
            "bad",
            T,
            |_| Err(Failure { code: 2, msg: "no".into() }),
            |_, _| Probe::Decided(Ok(())),
        );
        assert_eq!(r.err().unwrap().code, 2);
    }

    /// Any failure to connect to one resolved address moves on to the next; the kernel errors a
    /// host-name bind meets in practice (IPv6 disabled, a sandbox that refuses a family, a down
    /// interface) are connect failures, not answers.
    #[test]
    #[cfg(target_os = "linux")] // the errno numbers are Linux's
    fn every_connect_errno_moves_on_to_the_next_address() {
        for (name, errno) in [("EPERM", 1), ("EACCES", 13), ("EAFNOSUPPORT", 97), ("ENETDOWN", 100)] {
            let e = ureq::Error::Io(std::io::Error::from_raw_os_error(errno));
            assert!(super::no_connection(&e), "{name} (os error {errno}) on the first address must move on: {e}");
        }
    }

    /// The same, through the walk: a connect failure on [::1] reaches 127.0.0.1.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_connect_errno_on_the_first_address_reaches_the_second() {
        for errno in [1, 13, 97, 100] {
            let mut seen = 0;
            let r = first_connection(two(), T, |a, _| {
                seen += 1;
                if a.is_ipv6() {
                    let e = ureq::Error::Io(std::io::Error::from_raw_os_error(errno));
                    if super::no_connection(&e) {
                        Probe::NoConnection(Failure { code: 1, msg: e.to_string() })
                    } else {
                        Probe::Decided(Err(Failure { code: 1, msg: e.to_string() }))
                    }
                } else {
                    Probe::Decided(Ok(()))
                }
            });
            assert!(r.is_ok(), "os error {errno}: {:?}", r.err().map(|f| f.msg));
            assert_eq!(seen, 2, "os error {errno}");
        }
    }

    /// A failure on a connection that was already made, or a spent budget, decides the address:
    /// the walk does not move on.
    #[test]
    fn a_failure_after_connecting_or_a_timeout_does_not_move_on() {
        use std::io::ErrorKind::*;
        for kind in [ConnectionReset, ConnectionAborted, BrokenPipe, UnexpectedEof] {
            let e = ureq::Error::Io(std::io::Error::from(kind));
            assert!(!super::no_connection(&e), "{kind:?} must decide the address");
        }
        let e = ureq::Error::Timeout(ureq::Timeout::Global);
        assert!(!super::no_connection(&e), "a global timeout must decide the address");
    }
}
