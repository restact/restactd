//! ADR-0117: parsing and classification units behind the Host allowlist, the CORS origin list and
//! the non-loopback bind interlock. (HE-1 may fold these into `origin_guard.rs`'s own test module.)

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::origin_guard::{bind_requires_allowlist, unauthenticated_bind_refused, CorsOrigins, HostAllowlist};

#[test]
fn parse_allowed_hosts_grammar() {
    for raw in [None, Some(""), Some("  ")] {
        let a = HostAllowlist::parse(raw).unwrap();
        assert!(!a.is_configured(), "{raw:?} must not count as configured");
        assert!(a.permits("localhost"));
        assert!(!a.permits("a.example"));
    }
    let a = HostAllowlist::parse(Some("a.example, B.Example")).unwrap();
    assert!(a.is_configured());
    assert!(a.permits("a.example:1"));
    assert!(a.permits("b.example"));
    for ok in ["[::1]", "[2001:db8::1]", "192.168.1.5"] {
        HostAllowlist::parse(Some(ok)).unwrap_or_else(|e| panic!("{ok:?} must parse: {e}"));
    }
    let star = HostAllowlist::parse(Some("*")).unwrap();
    assert!(star.is_configured());
    assert!(star.permits("anything.example:9"));
    assert!(star.rmcp_hosts().is_none(), "`*` disables rmcp's check");

    for bad in [
        "a.example:443",
        "http://a.example",
        "a.example/x",
        "u@a.example",
        ".example.com",
        "*.example.com",
        "*,a.example",
        "::1",
    ] {
        let e = HostAllowlist::parse(Some(bad)).expect_err(bad);
        assert!(e.contains(bad), "the error must name the entry {bad:?}: {e}");
    }
}

#[test]
fn permits_matches_host_part_only() {
    let a = HostAllowlist::parse(Some("a.example")).unwrap();
    assert!(a.permits("a.example"));
    assert!(a.permits("a.example:8080"));
    assert!(a.permits("A.EXAMPLE:1"));
    assert!(a.permits("localhost:9"));
    assert!(a.permits("[::1]:80"));
    assert!(!a.permits("localhost."), "no trailing-dot stripping");
    assert!(!a.permits("127.0.0.2"), "only 127.0.0.1 is built in");
    assert!(!a.permits("b.example"));
}

#[test]
fn bind_classification() {
    for loopback in ["127.0.0.1:0", "[::1]:0", "[::ffff:127.0.0.1]:0"] {
        assert!(!bind_requires_allowlist(&loopback.parse().unwrap()), "{loopback}");
    }
    for open in ["0.0.0.0:0", "[::]:0", "192.168.1.5:0"] {
        assert!(bind_requires_allowlist(&open.parse().unwrap()), "{open}");
    }
}

#[test]
fn unauthenticated_bind_classification() {
    // restactd#998: only a non-loopback address with no authentication and no opt-out refuses.
    for open in ["0.0.0.0:0", "[::]:0", "192.168.1.5:0"] {
        let a = open.parse().unwrap();
        assert!(unauthenticated_bind_refused(&a, false, false), "{open}");
        assert!(!unauthenticated_bind_refused(&a, true, false), "{open} with authentication");
        assert!(!unauthenticated_bind_refused(&a, false, true), "{open} with the opt-out");
    }
    for loopback in ["127.0.0.1:0", "[::1]:0", "[::ffff:127.0.0.1]:0"] {
        assert!(!unauthenticated_bind_refused(&loopback.parse().unwrap(), false, false), "{loopback}");
    }
}

#[test]
fn cors_origins_parse_matches_cors_layer() {
    assert!(matches!(CorsOrigins::parse(None), CorsOrigins::Off));
    assert!(matches!(CorsOrigins::parse(Some("")), CorsOrigins::Off));
    assert!(matches!(CorsOrigins::parse(Some("*")), CorsOrigins::Any));
    match CorsOrigins::parse(Some("http://a, http://b")) {
        CorsOrigins::List(v) => assert_eq!(v.len(), 2),
        _ => panic!("expected a list"),
    }
}

#[test]
fn ipv6_entries_are_canonicalized_and_ports_named() {
    let a = HostAllowlist::parse(Some("[2001:0db8::1]")).unwrap();
    assert!(a.permits("[2001:db8::1]:80"));
    let m = HostAllowlist::parse(Some("[::ffff:102:304]")).unwrap();
    assert!(m.permits("[::ffff:102:304]:80"), "the hex form browsers send");
    assert!(m.permits("[::ffff:1.2.3.4]"));
    assert!(m.rmcp_hosts().unwrap().iter().any(|h| h == "[::ffff:102:304]"));
    let e = HostAllowlist::parse(Some("[::1]:8080")).expect_err("port after bracket");
    assert!(e.contains("port"), "{e}");
}
