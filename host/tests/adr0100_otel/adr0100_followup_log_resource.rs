//! ADR-0100 2026-09-29 follow-up: the OTLP LOG exports carry the provider's
//! resource (`service.name` from `OTEL_SERVICE_NAME`). Before the fix
//! `GraftLogProcessor` did not forward `set_resource`, so every log export
//! carried `resource.attributes: []` (a backend files it as
//! `unknown_service`) while traces and metrics were correct.
//!
//! Two paths, one assertion each:
//! - direct: a record with no trace context (the boot/lifecycle line) goes
//!   straight to the batch processor;
//! - graft-buffered: a request-scoped record (real trace id) is held in the
//!   graft table and released through the `set_log_sink` closure.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_otel -- adr0100_followup_log_resource::`.

#![cfg(feature = "otel")]
use crate::c7a_host;
use crate::otlp_stub;

use crate::private_tempdir;

use std::time::Duration;

use c7a_host::HostProc;
use otlp_stub::{log_records, LogRec, OtlpStub};

const NAME: &str = "followup-log-resource";

fn run() -> Vec<LogRec> {
    let stub = OtlpStub::start();
    let data = private_tempdir::private_tempdir();
    let mut host = HostProc::start_in(
        data.path(),
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
            ("OTEL_SERVICE_NAME", NAME),
            ("RESTACT_ACCESS_LOG", "1"),
            ("RESTACT_LOG_FORMAT", "json"),
        ],
    );
    assert!((200..300).contains(&host.put("/act/frws/x", r#"{"k":"v"}"#)));
    assert_eq!(host.get("/act/frws/x"), 200);
    host.sigterm();
    assert!(host.wait_exit(Duration::from_secs(15)).is_some(), "host must exit");
    stub.wait_for(Duration::from_secs(20), |r| !log_records(r).is_empty());
    log_records(&stub.requests())
}

fn is_traceless(r: &LogRec) -> bool {
    r.trace_id().chars().all(|c| c == '0')
}

fn direct_path_log_export_carries_service_name() {
    let recs = run();
    let direct: Vec<&LogRec> = recs.iter().filter(|r| is_traceless(r)).collect();
    assert!(!direct.is_empty(), "control: a trace-less record (direct path) must export; got {} records", recs.len());
    for r in &direct {
        assert_eq!(r.resource_attr_str("service.name").as_deref(), Some(NAME), "direct path: {:?}", r.rec);
    }
}

fn graft_buffered_log_export_carries_service_name() {
    let recs = run();
    let buffered: Vec<&LogRec> = recs.iter().filter(|r| !is_traceless(r)).collect();
    assert!(
        !buffered.is_empty(),
        "control: a trace-carrying record (graft-buffered path) must export; got {} records",
        recs.len()
    );
    for r in &buffered {
        assert_eq!(r.resource_attr_str("service.name").as_deref(), Some(NAME), "buffered path: {:?}", r.rec);
    }
}

#[test]
fn adr0100_followup_log_resource_batch_01() {
    batch!(direct_path_log_export_carries_service_name, graft_buffered_log_export_carries_service_name,);
}
