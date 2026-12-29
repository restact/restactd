//! A native verb's `NativeCtx::block_on` returns its future's output on the default in-process backend and
//! under process isolation (ADR-0052; restactd#2059): a plain value and a timer, over HTTP on a real host. The
//! handler reports whether it ran in an isolation worker, so the isolated cell cannot pass on the parent.
//!
//! The target has its own `main` (`harness = false`), see `support/native_driver.rs`.
//!
//! Run with `cargo test -p restactd --test native_block_on_2059`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};

#[path = "support/bound_port.rs"]
mod bound_port;
#[path = "common/kill_on_drop.rs"]
mod kill_on_drop;
#[path = "support/native_driver.rs"]
mod native_driver;
#[path = "common/private_tempdir.rs"]
mod private_tempdir;

const CHILD: &str = "NATIVE_BLOCK_ON_CHILD";

const CELLS: [(&str, bool); 2] = [
    ("a_native_block_on_runs_its_future_on_the_in_process_backend", false),
    ("a_native_block_on_runs_its_future_under_process_isolation", true),
];

fn builder() -> HostBuilder {
    let spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).register_native_verb(
        "natblock:probe",
        spec,
        Arc::new(|ctx: &mut NativeCtx| {
            // A bare value, and one that needs the runtime's timer driver, so a runtime built without it fails too.
            let plain = ctx.block_on(async { 42 });
            let timed = ctx.block_on(async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                7
            });
            let worker = std::env::var_os("RESTACT_WORKER").is_some();
            Ok(serde_json::to_vec(&serde_json::json!({ "plain": plain, "timed": timed, "worker": worker }))
                .unwrap_or_default())
        }),
    )
}

fn main() -> std::process::ExitCode {
    let names: Vec<&'static str> = CELLS.iter().map(|(n, _)| *n).collect();
    native_driver::drive("native_block_on_2059", CHILD, &names, builder, &|name| {
        probe(CELLS.iter().find(|(n, _)| *n == name).unwrap().1)
    })
}

/// The verb answers 200, and both futures ran: the bound is on the answer the handler read back, not the status.
fn probe(isolated: bool) {
    let host = native_driver::start(CHILD, isolated, &[]);
    let (status, _, body) = native_driver::post(host.port, "/act/natblock:probe");
    assert_eq!(status, 200, "the native verb answers: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| panic!("a JSON body ({e}): {body}"));
    assert_eq!(v["plain"], 42, "block_on(async {{ 42 }}) returned Some(42) (backend isolated={isolated}): {body}");
    assert_eq!(v["timed"], 7, "block_on drove a timer (backend isolated={isolated}): {body}");
    assert_eq!(v["worker"], isolated, "the handler ran in a worker exactly when isolated: {body}");
}
