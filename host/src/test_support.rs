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

/// A port that refuses connections and stays reserved while the guard lives: one socket that is
/// bound but never `listen()`ed, so the kernel answers a connect with RST and no bind (std or
/// `:0`) can take the port. It is dual-stack (`[::]:0`) so `127.0.0.1`, `::1` and therefore
/// `localhost` are all held; where AF_INET6 is unavailable it holds IPv4 loopback only. Keep it
/// in a named binding THROUGH the dial (restact#605, restact#1045).
pub(crate) struct ClosedPort {
    port: u16,
    _socket: socket2::Socket,
}

impl ClosedPort {
    pub(crate) fn bind() -> Self {
        use socket2::{Domain, Protocol, Socket, Type};
        let dual = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).ok().and_then(|s| {
            s.set_only_v6(false).ok()?;
            let any: SocketAddr = "[::]:0".parse().ok()?;
            s.bind(&any.into()).ok()?;
            Some(s)
        });
        let socket = dual.unwrap_or_else(|| {
            let s = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).expect("socket");
            let addr: SocketAddr = "127.0.0.1:0".parse().expect("loopback addr");
            s.bind(&addr.into()).expect("bind an ephemeral port to hold it closed");
            s
        });
        let port = socket.local_addr().expect("local_addr").as_socket().expect("inet addr").port();
        Self { port, _socket: socket }
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

static PROXY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const PROXY_KEYS: [&str; 6] = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"];
const NO_PROXY_KEYS: [&str; 2] = ["NO_PROXY", "no_proxy"];

/// Points every proxy variable at `proxy_url` and clears `NO_PROXY` (ureq 3 honours it, so a
/// covering value would hide a missing `.proxy(None)`), under one process-wide lock shared by every
/// test that sets them. Restores the previous values on drop, even on panic.
pub(crate) struct ProxyEnv {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl ProxyEnv {
    pub(crate) fn route_all_to(proxy_url: &str) -> Self {
        let _lock = PROXY_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = PROXY_KEYS.iter().chain(NO_PROXY_KEYS.iter()).map(|k| (*k, std::env::var_os(k))).collect();
        for k in PROXY_KEYS {
            std::env::set_var(k, proxy_url);
        }
        for k in NO_PROXY_KEYS {
            std::env::remove_var(k);
        }
        Self { saved, _lock }
    }
}

impl Drop for ProxyEnv {
    fn drop(&mut self) {
        for (k, v) in self.saved.drain(..) {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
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
/// the lib tests mutate only variables a child does not act on (the proxy tests set the
/// proxy variables via [`ProxyEnv`], and no lib-test child makes an outbound HTTP call). Call it BEFORE setting the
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
