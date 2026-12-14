#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

#[path = "../support/bound_port.rs"]
pub(crate) mod bound_port;
#[path = "../support/c7a_host.rs"]
pub(crate) mod c7a_host;
#[path = "../support/c8_support.rs"]
pub(crate) mod c8_support;
#[path = "../support/c9_d5.rs"]
pub(crate) mod c9_d5;
#[path = "../support/c9_host.rs"]
pub(crate) mod c9_host;
#[path = "../support/openbao_stub.rs"]
pub(crate) mod openbao_stub;
#[path = "../support/otlp_stub.rs"]
pub(crate) mod otlp_stub;
#[path = "../common/drained.rs"]
pub(crate) mod drained;
#[path = "../common/private_tempdir.rs"]
pub(crate) mod private_tempdir;
#[path = "../common/shared_compile_cache.rs"]
pub(crate) mod shared_compile_cache;
#[path = "../common/site_pin.rs"]
pub(crate) mod site_pin;


mod adr0100_b6_c7b_print_allowlist;
#[cfg(feature = "otel")]
mod adr0100_c10_export_decouple;
#[cfg(feature = "otel")]
mod adr0100_c10_misconfigured_endpoint;
#[cfg(feature = "otel")]
mod adr0100_c7a_boot_line_and_query;
mod adr0100_c7a_d1_confinement;
#[cfg(feature = "otel")]
mod adr0100_c7a_d2_gating;
#[cfg(feature = "otel")]
mod adr0100_c7a_endpoint_guards;
#[cfg(feature = "otel")]
mod adr0100_c7a_shutdown;
#[cfg(feature = "otel")]
mod adr0100_c7a_span_export;
#[cfg(feature = "otel")]
mod adr0100_c7a_supply_chain;
#[cfg(feature = "otel")]
mod adr0100_c7b_body_allowlist_structure;
#[cfg(feature = "otel")]
mod adr0100_c7b_boot_line;
#[cfg(feature = "otel")]
mod adr0100_c7b_guest_text;
#[cfg(feature = "otel")]
mod adr0100_c7b_inproc_appender;
#[cfg(feature = "otel")]
mod adr0100_c7b_p2_exfiltration;
#[cfg(feature = "otel")]
mod adr0100_c8_adoption;
#[cfg(feature = "otel")]
mod adr0100_c8_async;
#[cfg(feature = "otel")]
mod adr0100_c8_bounds;
#[cfg(feature = "otel")]
mod adr0100_c8_egress;
#[cfg(feature = "otel")]
mod adr0100_c8_mcp_enduser;
#[cfg(feature = "otel")]
mod adr0100_c8_nongraft_sites;
#[cfg(feature = "otel")]
mod adr0100_c8_outbound_traceparent;
#[cfg(feature = "otel")]
mod adr0100_c8_sampler;
#[cfg(feature = "otel")]
mod adr0100_c8_stderr;
#[cfg(feature = "otel")]
#[cfg(target_os = "linux")]
mod adr0100_c8_worker;
#[cfg(feature = "otel")]
mod adr0100_c8_worker_env;
#[cfg(feature = "otel")]
mod adr0100_c9_no_identifiers;
#[cfg(feature = "otel")]
mod adr0100_c9_review1;
#[cfg(feature = "otel")]
mod adr0100_c9_sites;
#[cfg(feature = "otel")]
mod adr0100_c9_table;
#[cfg(feature = "otel")]
mod adr0100_c9_view;
#[cfg(feature = "otel")]
mod adr0100_deleg_appender;
#[cfg(feature = "otel")]
mod adr0100_deleg_attrs_not_metric;
#[cfg(feature = "otel")]
mod adr0100_followup_histograms;
#[cfg(feature = "otel")]
mod adr0100_followup_log_resource;
mod adr0100_hardening_f_port_bound_addr;
#[cfg(feature = "openbao")]
mod adr0100_hardening_openbao_plaintext_warn;
#[cfg(feature = "otel")]
mod adr0100_llm_provider_label;
mod adr0100_logbridge_credential_leak;
#[cfg(feature = "otel")]
mod adr0100_otlp_tls;
#[cfg(feature = "otel")]
mod adr0799_otel_http_no_global_tls_provider;
#[cfg(feature = "otel")]
mod adr0799_otel_https_no_global_tls_provider;

/// Run a test that mutates process-global telemetry or rustls state in a fresh child process,
/// so `cargo test` (single process) matches `cargo nextest` (one process per test).
#[cfg(feature = "otel")]
pub(crate) fn run_in_fresh_process(test_path: &str, body: impl FnOnce()) {
    if std::env::var_os("RESTACT_INPROC_OTEL_CHILD").is_some() {
        body();
        return;
    }
    // no-first-compile-lock: re-execs the test binary for process-global telemetry::init isolation
    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args(["--exact", test_path, "--nocapture"])
        .env("RESTACT_INPROC_OTEL_CHILD", "1")
        .output()
        .expect("re-exec test binary");
    assert!(
        out.status.success(),
        "fresh-process child {test_path} failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
