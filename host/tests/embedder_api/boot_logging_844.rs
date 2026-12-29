//! Every boot refusal or failure is logged exactly once, by the library, so an embedder that only
//! maps the returned `BootError` to an exit status still shows the operator one line, and the
//! stock binary adds no `Error:` line of its own. Children are re-exec'd (the environment is
//! process-global). The embedder child prints nothing itself.

use std::process::{Command, Stdio};

use restactd::HostBuilder;

/// The child half: not a test unless `BOOT_LOG_CHILD=1`.
#[test]
fn embedder_child() {
    if std::env::var("BOOT_LOG_CHILD").as_deref() != Ok("1") {
        return;
    }
    if let Err(e) = restactd::run(HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd"))) {
        let _code: std::process::ExitCode = e.into();
        std::process::exit(1);
    }
}

const SCRUB: &[&str] = &[
    "RESTACT_DATA_DIR",
    "RESTACT_DATABASE_URL",
    "RESTACT_ISOLATION",
    "RESTACT_ALLOWED_HOSTS",
    "RESTACT_ALLOW_UNAUTHENTICATED_BIND",
    "RESTACT_JWT_SECRET",
    "RESTACT_OIDC_ISSUER",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
    "RESTACT_EGRESS_ALLOW",
    "RESTACT_SECRETS_URL",
    "RESTACT_SECRETS_MOUNT",
    "RESTACT_WORKER",
    "RESTACT_ANCESTRY_GUARD",
    "RESTACT_OPENAPI_SPEC",
    "RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL",
];

/// `child` names the re-exec'd test, whose libtest output must show it ran.
fn run(mut c: Command, env: &[(&str, &str)], child: Option<&str>) -> (Option<i32>, String) {
    for v in SCRUB {
        c.env_remove(v);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.stdin(Stdio::null()).output().unwrap();
    if let Some(path) = child {
        crate::fresh_process::assert_ran_one(path, &String::from_utf8_lossy(&out.stdout));
    }
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn embedder(env: &[(&str, &str)]) -> (Option<i32>, String) {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "boot_logging_844::embedder_child", "--nocapture", "--test-threads=1"])
        .env("BOOT_LOG_CHILD", "1");
    run(c, env, Some("boot_logging_844::embedder_child"))
}

fn binary(env: &[(&str, &str)]) -> (Option<i32>, String) {
    run(Command::new(env!("CARGO_BIN_EXE_restactd")), env, None)
}

fn count(err: &str, text: &str) -> usize {
    err.lines().filter(|l| l.contains(text)).count()
}

fn no_error_line(err: &str) {
    assert!(!err.lines().any(|l| l.trim_start().starts_with("Error:")), "no second report; stderr: {err}");
}

fn embedder_with_an_occupied_port_gets_one_line_naming_the_failure() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = held.local_addr().unwrap().to_string();
    let (code, err) = embedder(&[("RESTACT_BIND", &bind)]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    assert_eq!(count(&err, "in use"), 1, "exactly one line naming the address in use; stderr: {err}");
}

fn worker_refusal_without_the_ancestry_guard_prints_once_in_the_binary() {
    let (code, err) = binary(&[("RESTACT_WORKER", "1")]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    assert_eq!(count(&err, "RESTACT_ANCESTRY_GUARD is not set"), 1, "stderr: {err}");
    no_error_line(&err);
}

fn worker_refusal_without_the_ancestry_guard_prints_once_in_an_embedder() {
    let (code, err) = embedder(&[("RESTACT_WORKER", "1")]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    assert_eq!(count(&err, "RESTACT_ANCESTRY_GUARD is not set"), 1, "stderr: {err}");
}

fn unreadable_openapi_spec_is_one_fatal_line_in_an_embedder() {
    let (code, err) = embedder(&[("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_OPENAPI_SPEC", "/nonexistent.yaml")]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    let fatal = err.lines().filter(|l| l.contains("fatal:") && l.contains("RESTACT_OPENAPI_SPEC")).count();
    assert_eq!(fatal, 1, "one fatal line naming the setting; stderr: {err}");
}

fn unreadable_openapi_spec_adds_no_error_line_in_the_binary() {
    let (code, err) = binary(&[("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_OPENAPI_SPEC", "/nonexistent.yaml")]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    assert_eq!(count(&err, "RESTACT_OPENAPI_SPEC"), 1, "one line naming the setting; stderr: {err}");
    assert!(err.contains("fatal:"), "logged as fatal; stderr: {err}");
    no_error_line(&err);
}

fn junk_per_principal_cap_is_one_fatal_line_in_an_embedder() {
    let (code, err) = embedder(&[("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL", "junk")]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    let fatal =
        err.lines().filter(|l| l.contains("fatal:") && l.contains("RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL")).count();
    assert_eq!(fatal, 1, "one fatal line naming the setting; stderr: {err}");
}

fn junk_per_principal_cap_adds_no_error_line_in_the_binary() {
    let (code, err) = binary(&[("RESTACT_BIND", "127.0.0.1:0"), ("RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL", "junk")]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    assert_eq!(count(&err, "RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL"), 1, "one line naming the setting; stderr: {err}");
    assert!(err.contains("fatal:"), "logged as fatal; stderr: {err}");
    no_error_line(&err);
}

fn binary_on_an_occupied_port_prints_one_fatal_line_and_no_error_line() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = held.local_addr().unwrap().to_string();
    let (code, err) = binary(&[("RESTACT_BIND", &bind)]);
    assert_eq!(code, Some(1), "exit code; stderr: {err}");
    let fatal = err.lines().filter(|l| l.contains("fatal:") && l.contains("in use")).count();
    assert_eq!(fatal, 1, "exactly one fatal line; stderr: {err}");
    no_error_line(&err);
}

#[test]
fn boot_logging_844_batch_01() {
    batch!(
        embedder_with_an_occupied_port_gets_one_line_naming_the_failure,
        worker_refusal_without_the_ancestry_guard_prints_once_in_the_binary,
    );
}

#[test]
fn boot_logging_844_batch_02() {
    batch!(
        worker_refusal_without_the_ancestry_guard_prints_once_in_an_embedder,
        unreadable_openapi_spec_is_one_fatal_line_in_an_embedder,
        unreadable_openapi_spec_adds_no_error_line_in_the_binary,
    );
}

#[test]
fn boot_logging_844_batch_03() {
    batch!(
        junk_per_principal_cap_is_one_fatal_line_in_an_embedder,
        junk_per_principal_cap_adds_no_error_line_in_the_binary,
        binary_on_an_occupied_port_prints_one_fatal_line_and_no_error_line,
    );
}
