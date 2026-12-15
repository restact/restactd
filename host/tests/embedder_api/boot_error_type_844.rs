//! The shape of the public `BootError`: `run` returns it, it is a `std::error::Error` whose `Display`
//! names the reason, and `exit_code()` / `From<BootError> for ExitCode` give the status the binary
//! exits with (1 for every refusal). The three refusals run in sequence in one test because the
//! environment is process-global.

use std::process::ExitCode;

use restactd::{BootError, HostBuilder};

fn code_is_1(c: ExitCode) -> bool {
    format!("{c:?}") == format!("{:?}", ExitCode::from(1))
}

fn refuse(env: &[(&str, &str)]) -> BootError {
    for (k, v) in env {
        std::env::set_var(k, v);
    }
    let e = restactd::run(HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")))
        .expect_err("the refusal must come back as an Err");
    for (k, _) in env {
        std::env::remove_var(k);
    }
    e
}

fn assert_std_error<E: std::error::Error + Send + Sync + 'static>(_: &E) {}

#[test]
fn boot_error_carries_the_reason_and_exit_one() {
    // `refuse` sets process environment, which sibling tests' child hosts would inherit.
    crate::fresh_process::run_in_fresh_process("boot_error_type_844::boot_error_carries_the_reason_and_exit_one", body);
}

fn body() {
    let e = refuse(&[("RESTACT_BIND", "0.0.0.0:9794")]);
    assert_std_error(&e);
    assert!(e.to_string().contains("RESTACT_ALLOWED_HOSTS"), "Display: {e}");
    assert!(code_is_1(e.exit_code()));
    assert!(code_is_1(ExitCode::from(e)));

    let e = refuse(&[("RESTACT_BIND", "127.0.0.1:9795"), ("RESTACT_EGRESS_ALLOW", "example.com:443")]);
    assert!(e.to_string().contains("no secrets mount is in service"), "Display: {e}");
    assert!(code_is_1(e.exit_code()));
}
