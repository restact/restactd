//! restact#505: `restactd healthcheck [--ready] [--timeout D]` (see docs/operate/docker.md).
//! Black-box against the built binary. The target is read from `RESTACT_BIND`, the host and port it names;
//! exit 0 on a 200, 1 on anything else, 2 on a usage or address error; silent on success and
//! one stderr line on failure.
//!
//! The failure cases would also read "exit 2" while the subcommand does not exist, so every
//! refusal test runs a passing control first: if `healthcheck` is an unknown subcommand the
//! control fails and names the cause.

use crate::private_tempdir;
use crate::bound_port;

use bound_port::{closed_port, free_port, BoundHost};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn run(args: &[&str], bind: &str, data: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_restactd"))
        .args(args)
        .env("RESTACT_BIND", bind)
        .env("RESTACT_DATA_DIR", data.join("must-not-exist"))
        .env_remove("RESTACT_JWT_SECRET")
        .stdin(Stdio::null())
        .output()
        .expect("spawn restactd")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn assert_silent_success(o: &Output, what: &str) {
    assert_eq!(
        o.status.code(),
        Some(0),
        "{what}: exit 0; stdout {:?} stderr {:?}",
        out(o),
        err(o)
    );
    assert_eq!(out(o), "", "{what}: stdout silent");
    assert_eq!(err(o), "", "{what}: stderr silent");
}

fn assert_one_stderr_line(o: &Output, what: &str) {
    let e = err(o);
    assert!(
        e.ends_with('\n'),
        "{what}: newline-terminated stderr: {e:?}"
    );
    assert_eq!(
        e.lines().count(),
        1,
        "{what}: exactly one stderr line: {e:?}"
    );
    assert_eq!(out(o), "", "{what}: stdout silent");
}

/// A control that proves the subcommand exists and works, so a refusal below is a refusal of
/// the input and not of an unknown subcommand.
fn control_passes(host: &BoundHost, data: &Path) {
    let bind = format!("127.0.0.1:{}", host.port.unwrap());
    let o = run(&["healthcheck"], &bind, data);
    assert_silent_success(&o, "control: healthcheck against a live host");
}

fn live_host() -> BoundHost {
    BoundHost::start("127.0.0.1:0", &[])
}

fn healthz_on_a_live_host_exits_0_and_is_silent() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    let bind = format!("127.0.0.1:{}", host.port.unwrap());
    assert_silent_success(&run(&["healthcheck"], &bind, d.path()), "healthcheck");
    assert!(
        !d.path().join("must-not-exist").exists(),
        "healthcheck must not create or open a data dir"
    );
}

/// `localhost` resolves to ::1 first on some machines; the probe tries each resolved address, so
/// a host on 127.0.0.1 or on ::1 is found whatever the order.
fn localhost_bind_finds_a_host_on_either_loopback_family() {
    use std::net::ToSocketAddrs;
    let mut families = vec!["127.0.0.1:0"];
    let resolves_to_v6 = "localhost:80"
        .to_socket_addrs()
        .map(|mut it| it.any(|a| a.ip() == std::net::Ipv6Addr::LOCALHOST))
        .unwrap_or(false);
    if resolves_to_v6 {
        if std::net::TcpListener::bind("[::1]:0").is_ok() {
            families.push("[::1]:0");
        } else {
            eprintln!("skipping the ::1 iteration: [::1] cannot be bound here");
        }
    }
    for fam in families {
        let host = BoundHost::start(fam, &[]);
        let d = private_tempdir::private_tempdir();
        let bind = format!("localhost:{}", host.port.unwrap());
        assert_silent_success(
            &run(&["healthcheck"], &bind, d.path()),
            &format!("RESTACT_BIND=localhost:<port> against a host on {fam}"),
        );
    }
}

fn ready_flag_probes_readyz_and_exits_0_on_a_live_host() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    let bind = format!("127.0.0.1:{}", host.port.unwrap());
    assert_silent_success(
        &run(&["healthcheck", "--ready"], &bind, d.path()),
        "healthcheck --ready",
    );
}

fn unspecified_ipv4_bind_maps_to_loopback() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    let bind = format!("0.0.0.0:{}", host.port.unwrap());
    assert_silent_success(
        &run(&["healthcheck"], &bind, d.path()),
        "RESTACT_BIND=0.0.0.0:<port>",
    );
}

fn closed_port_exits_1_within_the_timeout_with_one_stderr_line() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    control_passes(&host, d.path());
    let closed = closed_port();
    let bind = format!("127.0.0.1:{closed}");
    let t0 = Instant::now();
    let o = run(&["healthcheck"], &bind, d.path());
    let took = t0.elapsed();
    assert_eq!(
        o.status.code(),
        Some(1),
        "closed port is exit 1; stderr {:?}",
        err(&o)
    );
    assert_one_stderr_line(&o, "closed port");
    let url = format!("{bind}/healthz");
    assert_eq!(
        err(&o).matches(&url).count(),
        1,
        "the failure line names the URL once: {:?}",
        err(&o)
    );
    assert!(
        took < Duration::from_secs(5),
        "a closed port answers within the 3 s default timeout, took {took:?}"
    );
}

fn port_zero_is_a_usage_error_exit_2_with_one_stderr_line() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    control_passes(&host, d.path());
    let o = run(&["healthcheck"], "127.0.0.1:0", d.path());
    assert_eq!(
        o.status.code(),
        Some(2),
        "port 0 cannot be probed: exit 2; stderr {:?}",
        err(&o)
    );
    assert_one_stderr_line(&o, "port 0");
    let o = run(&["healthcheck"], "0.0.0.0:0", d.path());
    assert_eq!(
        o.status.code(),
        Some(2),
        "0.0.0.0:0 also exit 2; stderr {:?}",
        err(&o)
    );
}

fn bad_timeout_value_is_a_usage_error() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    control_passes(&host, d.path());
    let bind = format!("127.0.0.1:{}", host.port.unwrap());
    let o = run(&["healthcheck", "--timeout", "soon"], &bind, d.path());
    assert_eq!(
        o.status.code(),
        Some(2),
        "unparseable --timeout: exit 2; stderr {:?}",
        err(&o)
    );
    // and a good one is accepted
    assert_silent_success(
        &run(&["healthcheck", "--timeout", "2s"], &bind, d.path()),
        "--timeout 2s",
    );
}

/// A one-connection-at-a-time HTTP stub. Records each request's head and answers with
/// `respond(path)`: `Some(status)` replies, `None` accepts and stays silent (a hung server).
struct Stub {
    port: u16,
    heads: Arc<Mutex<Vec<String>>>,
}

fn stub(respond: fn(&str) -> Option<u16>) -> Stub {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let heads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let h2 = heads.clone();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut s) = conn else { break };
            let mut buf = [0u8; 4096];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            h2.lock().unwrap().push(head);
            match respond(&path) {
                Some(code) => {
                    let _ = write!(
                        s,
                        "HTTP/1.1 {code} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                }
                None => std::thread::sleep(Duration::from_secs(30)),
            }
        }
    });
    Stub { port, heads }
}

fn heads(s: &Stub) -> Vec<String> {
    s.heads.lock().unwrap().clone()
}

fn a_non_200_answer_exits_1_with_one_stderr_line() {
    let d = private_tempdir::private_tempdir();
    let ok = stub(|_| Some(200));
    let o = run(
        &["healthcheck"],
        &format!("127.0.0.1:{}", ok.port),
        d.path(),
    );
    assert_silent_success(&o, "control: stub answering 200");
    assert_eq!(
        heads(&ok).len(),
        1,
        "the stub must have been hit exactly once (intercept fired)"
    );

    let s503 = stub(|_| Some(503));
    let o = run(
        &["healthcheck"],
        &format!("127.0.0.1:{}", s503.port),
        d.path(),
    );
    assert_eq!(
        o.status.code(),
        Some(1),
        "503 is exit 1; stderr {:?}",
        err(&o)
    );
    assert_one_stderr_line(&o, "503");
    assert!(
        err(&o).contains("503"),
        "the line says what failed: {:?}",
        err(&o)
    );
    assert_eq!(heads(&s503).len(), 1, "intercept fired");

    let s204 = stub(|_| Some(204));
    let o = run(
        &["healthcheck"],
        &format!("127.0.0.1:{}", s204.port),
        d.path(),
    );
    assert_eq!(
        o.status.code(),
        Some(1),
        "only 200 is healthy; 204 is exit 1; stderr {:?}",
        err(&o)
    );
}

fn request_shape_is_get_healthz_then_readyz_with_a_loopback_host_and_no_origin() {
    let d = private_tempdir::private_tempdir();
    let s = stub(|_| Some(200));
    let bind = format!("127.0.0.1:{}", s.port);
    assert_silent_success(&run(&["healthcheck"], &bind, d.path()), "healthcheck");
    assert_silent_success(
        &run(&["healthcheck", "--ready"], &bind, d.path()),
        "healthcheck --ready",
    );
    let h = heads(&s);
    assert_eq!(h.len(), 2, "intercept fired once per invocation: {h:?}");
    assert!(
        h[0].starts_with("GET /healthz "),
        "first request: {:?}",
        h[0]
    );
    assert!(
        h[1].starts_with("GET /readyz "),
        "--ready request: {:?}",
        h[1]
    );
    for head in &h {
        let lower = head.to_ascii_lowercase();
        assert!(
            !lower.contains("\r\norigin:"),
            "no Origin header (ADR-0117): {head:?}"
        );
        let host_ok = lower.contains("\r\nhost: 127.0.0.1")
            || lower.contains("\r\nhost: localhost")
            || lower.contains("\r\nhost: [::1]");
        assert!(
            host_ok,
            "Host is a loopback literal (ADR-0117 always admits it): {head:?}"
        );
    }
}

fn ready_503_is_exit_1_while_plain_healthz_still_passes() {
    let d = private_tempdir::private_tempdir();
    let s = stub(|p| if p == "/readyz" { Some(503) } else { Some(200) });
    let bind = format!("127.0.0.1:{}", s.port);
    assert_silent_success(
        &run(&["healthcheck"], &bind, d.path()),
        "plain healthcheck sees /healthz 200",
    );
    let o = run(&["healthcheck", "--ready"], &bind, d.path());
    assert_eq!(
        o.status.code(),
        Some(1),
        "--ready follows /readyz: exit 1; stderr {:?}",
        err(&o)
    );
    assert_one_stderr_line(&o, "--ready 503");
}

fn a_hung_server_is_cut_at_the_timeout_with_exit_1() {
    let d = private_tempdir::private_tempdir();
    let ok = stub(|_| Some(200));
    assert_silent_success(
        &run(
            &["healthcheck", "--timeout", "1s"],
            &format!("127.0.0.1:{}", ok.port),
            d.path(),
        ),
        "control: --timeout 1s against a prompt server",
    );
    let hung = stub(|_| None);
    let t0 = Instant::now();
    let o = run(
        &["healthcheck", "--timeout", "1s"],
        &format!("127.0.0.1:{}", hung.port),
        d.path(),
    );
    let took = t0.elapsed();
    assert_eq!(
        o.status.code(),
        Some(1),
        "timeout is exit 1; stderr {:?}",
        err(&o)
    );
    assert_one_stderr_line(&o, "timeout");
    assert_eq!(
        heads(&hung).len(),
        1,
        "intercept fired: the request reached the stub"
    );
    assert!(
        took >= Duration::from_millis(800) && took < Duration::from_secs(6),
        "cut near 1 s, took {took:?}"
    );
}

fn unspecified_ipv6_bind_maps_to_ipv6_loopback() {
    let Ok(l) = TcpListener::bind("[::1]:0") else {
        eprintln!("skipping: no IPv6 loopback on this machine");
        return;
    };
    // Keep the probe listener: dropping it and binding the port again races parallel tests.
    let port = l.local_addr().unwrap().port();
    let heads: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let h2 = heads.clone();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = l.accept() {
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            h2.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    let d = private_tempdir::private_tempdir();
    let o = run(&["healthcheck"], &format!("[::]:{port}"), d.path());
    assert_silent_success(&o, "RESTACT_BIND=[::]:<port> maps to [::1]");
    assert_eq!(heads.lock().unwrap().len(), 1, "intercept fired");
}

/// The timeout bounds the TCP connect too (ureq 3's global timeout covers the connect, and there is no default timeout without it).
/// 192.0.2.1 is TEST-NET-1: an unreachable network fails fast, a black hole is cut at the
/// timeout, and only a connect that ignores `--timeout` runs long. The child gets its own outer
/// guard so a regression fails in 10 s instead of hanging.
fn the_timeout_bounds_the_tcp_connect() {
    let d = private_tempdir::private_tempdir();
    let ok = stub(|_| Some(200));
    assert_silent_success(
        &run(
            &["healthcheck", "--timeout", "1s"],
            &format!("127.0.0.1:{}", ok.port),
            d.path(),
        ),
        "control: --timeout 1s against a prompt server",
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .args(["healthcheck", "--timeout", "1s"])
        .env("RESTACT_BIND", format!("192.0.2.1:{}", free_port()))
        .env("RESTACT_DATA_DIR", d.path().join("must-not-exist"))
        .env_remove("RESTACT_JWT_SECRET")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn restactd");
    let t0 = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if t0.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("healthcheck --timeout 1s was still running after 10 s: the connect ignores the timeout");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let took = t0.elapsed();
    assert_eq!(status.code(), Some(1), "an unreachable address is exit 1");
    assert!(
        took < Duration::from_secs(3),
        "--timeout 1s bounds the whole probe, took {took:?}"
    );
}

fn a_negative_timeout_is_a_usage_error_with_one_stderr_line() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    control_passes(&host, d.path());
    let bind = format!("127.0.0.1:{}", host.port.unwrap());
    let o = run(&["healthcheck", "--timeout", "-1s"], &bind, d.path());
    assert_eq!(o.status.code(), Some(2), "--timeout -1s: exit 2; stderr {:?}", err(&o));
    assert_one_stderr_line(&o, "--timeout -1s");
}

fn an_overflowing_timeout_is_a_usage_error_not_a_panic() {
    let host = live_host();
    let d = private_tempdir::private_tempdir();
    control_passes(&host, d.path());
    let bind = format!("127.0.0.1:{}", host.port.unwrap());
    for bad in ["18446744073709551615s", "5\u{e9}"] {
        let o = run(&["healthcheck", "--timeout", bad], &bind, d.path());
        assert_eq!(
            o.status.code(),
            Some(2),
            "--timeout {bad:?}: exit 2; stderr {:?}",
            err(&o)
        );
        assert_one_stderr_line(&o, bad);
        assert!(
            !err(&o).contains("panicked"),
            "--timeout {bad:?}: no panic text: {:?}",
            err(&o)
        );
    }
}

/// restact#502: the probe never reads a proxy variable. With every proxy variable pointing at a
/// stub that answers 200 and the target port closed, the exit is 1 and the proxy saw nothing.
fn proxy_variables_are_ignored() {
    let d = private_tempdir::private_tempdir();
    let proxy = stub(|_| Some(200));
    let closed = closed_port();
    let purl = format!("http://127.0.0.1:{}", proxy.port);
    let o = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .arg("healthcheck")
        .env("RESTACT_BIND", format!("127.0.0.1:{closed}"))
        .env("RESTACT_DATA_DIR", d.path().join("must-not-exist"))
        .env_remove("RESTACT_JWT_SECRET")
        .env("HTTP_PROXY", &purl)
        .env("http_proxy", &purl)
        .env("ALL_PROXY", &purl)
        .env("all_proxy", &purl)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .stdin(Stdio::null())
        .output()
        .expect("spawn restactd");
    assert_eq!(o.status.code(), Some(1), "closed port is unhealthy; stderr {:?}", err(&o));
    assert_one_stderr_line(&o, "closed port behind proxy variables");
    assert!(heads(&proxy).is_empty(), "the proxy must not be used: {:?}", heads(&proxy));
}

/// restact#502: a 3xx is reported, not followed.
fn a_redirect_is_reported_not_followed() {
    let d = private_tempdir::private_tempdir();
    let target = stub(|_| Some(200));
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let location = format!("http://127.0.0.1:{}/healthz", target.port);
    let hits = Arc::new(Mutex::new(0u32));
    let h2 = hits.clone();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut s) = conn else { break };
            let mut buf = [0u8; 4096];
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            *h2.lock().unwrap() += 1;
            let _ = write!(
                s,
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    let o = run(&["healthcheck"], &format!("127.0.0.1:{port}"), d.path());
    assert_eq!(o.status.code(), Some(1), "stderr {:?}", err(&o));
    assert_one_stderr_line(&o, "302");
    assert!(err(&o).contains("answered 302"), "the line says what answered: {:?}", err(&o));
    assert_eq!(*hits.lock().unwrap(), 1, "intercept fired: the redirecting server was hit once");
    assert!(heads(&target).is_empty(), "the redirect target must not be contacted");
}

#[test]
fn cli_healthcheck_batch_01() {
    batch!(
        healthz_on_a_live_host_exits_0_and_is_silent,
        localhost_bind_finds_a_host_on_either_loopback_family,
        ready_flag_probes_readyz_and_exits_0_on_a_live_host,
        unspecified_ipv4_bind_maps_to_loopback,
    );
}

#[test]
fn cli_healthcheck_batch_02() {
    batch!(
        closed_port_exits_1_within_the_timeout_with_one_stderr_line,
        port_zero_is_a_usage_error_exit_2_with_one_stderr_line,
        bad_timeout_value_is_a_usage_error,
        a_non_200_answer_exits_1_with_one_stderr_line,
    );
}

#[test]
fn cli_healthcheck_batch_03() {
    batch!(
        request_shape_is_get_healthz_then_readyz_with_a_loopback_host_and_no_origin,
        ready_503_is_exit_1_while_plain_healthz_still_passes,
        a_hung_server_is_cut_at_the_timeout_with_exit_1,
        unspecified_ipv6_bind_maps_to_ipv6_loopback,
    );
}

#[test]
fn cli_healthcheck_batch_04() {
    batch!(
        the_timeout_bounds_the_tcp_connect,
        a_negative_timeout_is_a_usage_error_with_one_stderr_line,
        an_overflowing_timeout_is_a_usage_error_not_a_panic,
        proxy_variables_are_ignored,
    );
}

#[test]
fn cli_healthcheck_batch_05() {
    batch!(
        a_redirect_is_reported_not_followed,
    );
}
