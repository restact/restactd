//! A native verb that returns `quota` or `timeout` the host did not raise is answered `422 invalid-input` naming
//! the code, with no `Retry-After`, on the default in-process backend and under process isolation (ADR-0052,
//! ADR-0147): the worker runs the same gate at its root. A `quota` or `timeout` the host's own machinery raises
//! keeps its status, and another code a native returns keeps its status, so the gate does not swallow the host's word.
//! Each handler reports whether it ran in an isolation worker, so an isolated cell cannot pass on the parent.
//!
//! The target has its own `main` (`harness = false`), see `support/native_driver.rs`.
//!
//! Run with `cargo test -p restactd --test native_forged_codes_2075`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use restactd::{HostBuilder, InvocationError, Limits, NativeCtx, NativeVerbSpec, Policy, VerbKind};

#[path = "support/bound_port.rs"]
mod bound_port;
#[path = "common/kill_on_drop.rs"]
mod kill_on_drop;
#[path = "support/native_driver.rs"]
mod native_driver;
#[path = "common/private_tempdir.rs"]
mod private_tempdir;

const CHILD: &str = "NATIVE_FORGED_CODES_CHILD";

/// What the caller is told: status, the problem's code and a fragment of its detail.
struct Want {
    status: u16,
    code: &'static str,
    detail_has: &'static str,
    /// The detail carries the handler's own message, so it says where the handler ran.
    echoes_handler: bool,
}

struct Cell {
    name: &'static str,
    isolated: bool,
    route: &'static str,
    env: &'static [(&'static str, &'static str)],
    want: Want,
}

const FORGED_QUOTA: Want = Want {
    status: 422,
    code: "invalid-input",
    detail_has: "raised 'quota', a code only the host may raise",
    echoes_handler: true,
};
const FORGED_TIMEOUT: Want = Want {
    status: 422,
    code: "invalid-input",
    detail_has: "raised 'timeout', a code only the host may raise",
    echoes_handler: true,
};
const FORGED_IN_FLIGHT: Want = Want {
    status: 422,
    code: "invalid-input",
    detail_has: "raised 'request-in-flight', a code only the host may raise",
    echoes_handler: true,
};
const HOST_TIMEOUT: Want = Want { status: 504, code: "timeout", detail_has: "", echoes_handler: false };
const HOST_QUOTA: Want = Want { status: 429, code: "quota", detail_has: "", echoes_handler: false };
const FORBIDDEN: Want =
    Want { status: 403, code: "forbidden", detail_has: "handler says forbidden", echoes_handler: true };

/// A cap of zero objects, so the first creation the native makes is refused by the host's own quota.
const NO_OBJECTS: &[(&str, &str)] = &[("RESTACT_QUOTA_OBJECTS", "0")];

const CELLS: [Cell; 12] = [
    Cell {
        name: "a_forged_quota_is_invalid_input_in_process",
        isolated: false,
        route: "/act/natforge:quota",
        env: &[],
        want: FORGED_QUOTA,
    },
    Cell {
        name: "a_forged_quota_is_invalid_input_under_process_isolation",
        isolated: true,
        route: "/act/natforge:quota",
        env: &[],
        want: FORGED_QUOTA,
    },
    Cell {
        name: "a_forged_timeout_is_invalid_input_in_process",
        isolated: false,
        route: "/act/natforge:timeout",
        env: &[],
        want: FORGED_TIMEOUT,
    },
    Cell {
        name: "a_forged_timeout_is_invalid_input_under_process_isolation",
        isolated: true,
        route: "/act/natforge:timeout",
        env: &[],
        want: FORGED_TIMEOUT,
    },
    Cell {
        name: "a_wall_expiry_the_host_raised_keeps_504_in_process",
        isolated: false,
        route: "/act/natforge:slow",
        env: &[],
        want: HOST_TIMEOUT,
    },
    Cell {
        name: "a_wall_expiry_the_host_raised_keeps_504_under_process_isolation",
        isolated: true,
        route: "/act/natforge:slow",
        env: &[],
        want: HOST_TIMEOUT,
    },
    Cell {
        name: "a_quota_the_host_raised_keeps_429_in_process",
        isolated: false,
        route: "/act/natforge/1:write",
        env: NO_OBJECTS,
        want: HOST_QUOTA,
    },
    Cell {
        name: "a_quota_the_host_raised_keeps_429_under_process_isolation",
        isolated: true,
        route: "/act/natforge/1:write",
        env: NO_OBJECTS,
        want: HOST_QUOTA,
    },
    Cell {
        name: "another_reserved_code_keeps_its_status_in_process",
        isolated: false,
        route: "/act/natforge:forbidden",
        env: &[],
        want: FORBIDDEN,
    },
    Cell {
        name: "another_reserved_code_keeps_its_status_under_process_isolation",
        isolated: true,
        route: "/act/natforge:forbidden",
        env: &[],
        want: FORBIDDEN,
    },
    Cell {
        name: "a_forged_request_in_flight_is_invalid_input_in_process",
        isolated: false,
        route: "/act/natforge:inflight",
        env: &[],
        want: FORGED_IN_FLIGHT,
    },
    Cell {
        name: "a_forged_request_in_flight_is_invalid_input_under_process_isolation",
        isolated: true,
        route: "/act/natforge:inflight",
        env: &[],
        want: FORGED_IN_FLIGHT,
    },
];

fn spec() -> NativeVerbSpec {
    NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"))
}

/// Whether this process is an isolation worker: only a worker carries the re-exec marker.
fn worker_note() -> String {
    format!("worker={}", std::env::var_os("RESTACT_WORKER").is_some())
}

/// A native that returns `code` with no host machinery behind it.
fn returning(code: &'static str) -> restactd::NativeHandler {
    Arc::new(move |_ctx: &mut NativeCtx| {
        Err(InvocationError { code: code.to_string(), message: format!("handler says {code} {}", worker_note()) })
    })
}

fn builder() -> HostBuilder {
    // The wall limit is far under the sleep, so the host's own deadline check is what raises the timeout.
    let mut slow = spec();
    slow.limits = Limits { wall_clock_ms: 50, ..slow.limits };
    // Creating the bound object is what the host's object cap refuses; the handler only relays that refusal.
    let mut write = spec();
    write.granted_data = true;
    write.imports = vec!["rest-act:plugin/object@0.1.0".to_string()];
    HostBuilder::new()
        .compile_child_exe(env!("CARGO_BIN_EXE_restactd"))
        .register_native_verb("natforge:quota", spec(), returning("quota"))
        .register_native_verb("natforge:timeout", spec(), returning("timeout"))
        .register_native_verb("natforge:forbidden", spec(), returning("forbidden"))
        .register_native_verb("natforge:inflight", spec(), returning("request-in-flight"))
        .register_native_verb(
            "natforge/{id}:write",
            write,
            Arc::new(|ctx: &mut NativeCtx| {
                ctx.set("k", "v")?;
                Ok(b"written".to_vec())
            }),
        )
        .register_native_verb(
            "natforge:slow",
            slow,
            Arc::new(|_ctx: &mut NativeCtx| {
                std::thread::sleep(Duration::from_millis(600));
                Ok(b"late".to_vec())
            }),
        )
}

fn main() -> std::process::ExitCode {
    let names: Vec<&'static str> = CELLS.iter().map(|c| c.name).collect();
    native_driver::drive("native_forged_codes_2075", CHILD, &names, builder, &|name| {
        probe(CELLS.iter().find(|c| c.name == name).unwrap())
    })
}

fn probe(c: &Cell) {
    let host = native_driver::start(CHILD, c.isolated, c.env);
    let (status, retry, body) = native_driver::post(host.port, c.route);
    let v: serde_json::Value =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("a problem body ({e}), status {status}: {body}"));
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    let code = field("restact_code");
    let detail = field("detail");
    let ctx = format!("{} (isolated={}): {body}", c.route, c.isolated);
    assert_eq!(status, c.want.status, "status of {ctx}");
    assert_eq!(code, c.want.code, "code of {ctx}");
    assert!(detail.contains(c.want.detail_has), "the detail names {:?}: {ctx}", c.want.detail_has);
    if c.want.echoes_handler {
        let ran = format!("worker={}", c.isolated);
        assert!(
            detail.contains(&ran),
            "the handler ran with {ran}, so an isolated cell ran in a worker and the others did not: {ctx}"
        );
    }
    if c.want.status == 422 {
        assert_eq!(retry, None, "a refused forgery carries no Retry-After: {ctx}");
    }
}
