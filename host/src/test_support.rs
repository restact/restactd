//! Shared test-only helpers (restact#1030).
//!
//! The lib test binary runs every `#[cfg(test)]` test in one process, in parallel, and several
//! tests spawn the `restactd` binary as a child. A child inherits the parent's environment at
//! spawn time, so a spawned host must never see configuration it was not given explicitly.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::process::Command;

use crate::telemetry::OPENTELEMETRY_ENV_PREFIX;

/// `RESTACT_*` variables a spawned host legitimately receives from the test environment (CI
/// legs set them): the PostgreSQL backend, the runner / example artifact paths and the
/// "require the artifact" switches. Everything else under `RESTACT_*` and the OpenTelemetry
/// prefix ([`OPENTELEMETRY_ENV_PREFIX`]) is removed.
const FORWARD: &[&str] = &[
    "RESTACT_DATABASE_URL",
    "RESTACT_TEST_REQUIRE_PG",
    "RESTACT_JS_RUNNER_WASM",
    "RESTACT_PY_RUNNER_WASM",
    "RESTACT_DEMO_WASM",
    "RESTACT_RENDER_WASM",
    "RESTACT_RENDER_PDF_WASM",
    "RESTACT_REQUIRE_JS",
    "RESTACT_REQUIRE_PY",
    "RESTACT_REQUIRE_DEMO",
    "RESTACT_REQUIRE_SDK",
];

/// A reserved `127.0.0.1` port: the listener stays bound while this value is alive, so no other
/// test can be handed the port, and the address is free again on drop. Hold it until just before
/// the port is used (a child binds it, a dial expects a refusal) and drop it then; always use the
/// exact IPv4 [`addr`](Self::addr), never `localhost`, which may resolve to `::1` (restact#1045).
pub(crate) struct ReservedPort(TcpListener);

impl ReservedPort {
    pub(crate) fn bind() -> Self {
        Self(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("reserve an ephemeral loopback port"))
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.0.local_addr().expect("reserved port address")
    }
}

/// Proxy variables a spawned host's HTTP client would honour.
const PROXY: &[&str] = &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"];

/// The subset of `inherited` names to strip: every `RESTACT_*`, OpenTelemetry or proxy name that
/// is not forwarded. Pure, so the selection is testable on synthetic names.
fn keys_to_scrub<'a>(inherited: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    inherited
        .filter(|k| ((k.starts_with("RESTACT_") || k.starts_with(OPENTELEMETRY_ENV_PREFIX)) && !FORWARD.contains(k)) || PROXY.contains(k))
        .collect()
}

/// Remove every inherited `RESTACT_*`, OpenTelemetry and proxy variable that is not in [`FORWARD`]
/// from `cmd`. A `Command` captures the parent's environment at `spawn()`, so this strips what
/// is present when it is called (a variable a parallel test sets later is still inherited);
/// the lib tests mutate only variables a child does not act on (the egress proxy test sets the
/// proxy variables, and no lib-test child makes an outbound HTTP call). Call it BEFORE setting the
/// variables the test means the child to see.
pub(crate) fn scrub_inherited_env(cmd: &mut Command) {
    let inherited: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    for k in keys_to_scrub(inherited.iter().map(String::as_str)) {
        cmd.env_remove(k);
    }
    // `RESTACT_PG_ALLOW_PLAINTEXT` is flipped by the `pg` tests and no spawned child opens
    // PostgreSQL, so never inherit the live value.
    cmd.env_remove("RESTACT_PG_ALLOW_PLAINTEXT");
}

/// A `Command` for the built `restactd` binary with a scrubbed inherited environment.
pub(crate) fn host_command(bin: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(bin);
    scrub_inherited_env(&mut cmd);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_to_scrub_strips_restact_otel_and_proxy_but_keeps_forwarded_and_unrelated() {
        let otel_x = format!("{OPENTELEMETRY_ENV_PREFIX}X_1030");
        let otel_endpoint = format!("{OPENTELEMETRY_ENV_PREFIX}EXPORTER_OTLP_ENDPOINT");
        let names = [
            "RESTACT_X_1030",
            "RESTACT_SECRETS_URL",
            otel_x.as_str(),
            otel_endpoint.as_str(),
            "HTTP_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "RESTACT_DATABASE_URL",
            "RESTACT_JS_RUNNER_WASM",
            "RESTACT_REQUIRE_JS",
            "PATH",
            "HOME",
            "MY_RESTACT_X",
        ];
        let got = keys_to_scrub(names.iter().copied());
        assert_eq!(
            got,
            ["RESTACT_X_1030", "RESTACT_SECRETS_URL", otel_x.as_str(), otel_endpoint.as_str(), "HTTP_PROXY", "https_proxy", "ALL_PROXY"]
        );
    }

    #[test]
    fn scrub_marks_inherited_names_removed_on_the_command() {
        // No environment mutation: whatever the process holds, the plain-text opt-out is
        // always marked removed, and no forwarded name is ever marked.
        let cmd = host_command("true");
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.iter().any(|(k, v)| *k == "RESTACT_PG_ALLOW_PLAINTEXT" && v.is_none()));
        assert!(envs.iter().all(|(k, _)| !FORWARD.iter().any(|f| *k == *f)));
    }

    // --- restact#1045 gap 1: a port reservation that stays bound -------------------------------

    #[test]
    fn a_held_port_reservation_refuses_a_second_bind_on_the_same_addr() {
        let reserved = ReservedPort::bind();
        let addr = reserved.addr();
        assert!(
            std::net::TcpListener::bind(addr).is_err(),
            "{addr} must stay bound while the reservation is held"
        );
    }

    #[test]
    fn a_port_reservation_is_the_exact_ipv4_loopback_addr() {
        let reserved = ReservedPort::bind();
        let addr = reserved.addr();
        assert_eq!(addr.ip(), std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        assert_ne!(addr.port(), 0, "the OS-assigned port, not the 0 request");
    }

    #[test]
    fn two_live_port_reservations_never_share_a_port() {
        let a = ReservedPort::bind();
        let b = ReservedPort::bind();
        assert_ne!(a.addr().port(), b.addr().port());
    }

    #[test]
    fn dropping_a_port_reservation_frees_the_addr() {
        let addr = {
            let reserved = ReservedPort::bind();
            reserved.addr()
        };
        // The port is free again once the reservation is gone (a refused-connection test
        // drops it deliberately and dials this exact addr).
        std::net::TcpListener::bind(addr).expect("the port is free after the reservation drops");
    }
}
