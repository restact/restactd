//! Follow-ups to `oss2_discovery_truthfulness` (oss-batch2, track N1).
//!
//! * A pinned runner that is absent, or matches its pin but cannot be registered, withdraws the
//!   tier exactly as a hash mismatch does; a runner reloaded from the store does not stand in.
//! * On a withdrawn tier a policy-only write to a still-running script verb succeeds and takes
//!   effect, while a code redeploy is still refused 415.
//! * A `RESTACT_DISABLE_EVENTS` value that is not a boolean switch refuses boot.

use crate::c7a_host;

use c7a_host::{http, spawn_expect_exit, status_of, HostProc};
use std::path::PathBuf;
use std::time::Duration;

fn runner_path(var: &str, dir: &str, file: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(var) {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../examples/{dir}/target/wasm32-wasip2/release/{file}"));
    default.exists().then_some(default)
}

struct Tier {
    media: &'static str,
    runner_env: &'static str,
    pin_env: &'static str,
    require: &'static str,
    path: fn() -> Option<PathBuf>,
    old_src: &'static str,
    new_src: &'static str,
}

const JS: Tier = Tier {
    media: "text/javascript",
    runner_env: "RESTACT_JS_RUNNER_WASM",
    pin_env: "RESTACT_JS_RUNNER_SHA",
    require: "RESTACT_REQUIRE_JS",
    path: || runner_path("RESTACT_JS_RUNNER_WASM", "js-runner", "js_runner.wasm"),
    old_src: r#"function invoke(i){ return "old:" + i; }"#,
    new_src: r#"function invoke(i){ return "new:" + i; }"#,
};

const PY: Tier = Tier {
    media: "text/x-python",
    runner_env: "RESTACT_PY_RUNNER_WASM",
    pin_env: "RESTACT_PY_RUNNER_SHA",
    require: "RESTACT_REQUIRE_PY",
    path: || runner_path("RESTACT_PY_RUNNER_WASM", "py-runner", "py_runner.wasm"),
    old_src: "def invoke(i):\n    return 'old:' + i\n",
    new_src: "def invoke(i):\n    return 'new:' + i\n",
};

fn runner_or_skip(t: &Tier) -> Option<PathBuf> {
    let p = (t.path)();
    if p.is_none() {
        if std::env::var(t.require).as_deref() == Ok("1") {
            panic!("{}=1 but the {} runner is not built", t.require, t.media);
        }
        eprintln!("SKIP: {} runner is not built", t.media);
    }
    p
}

fn discovery(host: &HostProc) -> serde_json::Value {
    let body =
        http().get(&format!("{}/.well-known/restact", host.base)).call().unwrap().into_body().read_to_string().unwrap();
    serde_json::from_str(&body).unwrap()
}

fn offers(host: &HostProc, media: &str) -> bool {
    discovery(host)["service"]["acceptedSourceLanguages"].as_array().unwrap().iter().any(|l| l == media)
}

fn deploy(host: &HostProc, route: &str, media: &str, src: &str) -> u16 {
    let url = format!("{}/act/modules?verb={route}&kind=action&lang={media}&wall_ms=30000", host.base);
    status_of(http().post(&url).header("Content-Type", media).send(src))
}

fn invoke(host: &HostProc, route: &str) -> (u16, String) {
    match http().post(&format!("{}/act/{route}", host.base)).send("x") {
        Ok(r) => (r.status().as_u16(), r.into_body().read_to_string().unwrap_or_default()),
        Err(e) => panic!("transport: {e}"),
    }
}

/// Boot 1 (no pin) deploys a script verb; boot 2 on the same data dir pins a runner that is
/// absent (`runner = None`) or is the garbage file `bad` whose own hash is the pin.
fn withdrawn_by_unregistrable_runner(t: &Tier, good: PathBuf, garbage_with_matching_pin: bool) {
    use sha2::{Digest, Sha256};
    let data = tempfile::tempdir().unwrap();
    let good_s = good.to_string_lossy().into_owned();
    {
        let host = HostProc::start_in(data.path(), &[(t.runner_env, good_s.as_str())]);
        assert_eq!(deploy(&host, "pin:old", t.media, t.old_src), 201);
    }
    let scratch = tempfile::tempdir().unwrap();
    let (runner, pin) = if garbage_with_matching_pin {
        let bad = scratch.path().join("runner.wasm");
        std::fs::write(&bad, b"not a component").unwrap();
        let pin: String = Sha256::digest(b"not a component").iter().map(|b| format!("{b:02x}")).collect();
        (bad.to_string_lossy().into_owned(), pin)
    } else {
        (scratch.path().join("absent.wasm").to_string_lossy().into_owned(), "0".repeat(64))
    };
    let host = HostProc::start_in(data.path(), &[(t.runner_env, runner.as_str()), (t.pin_env, pin.as_str())]);
    assert!(!offers(&host, t.media), "a pinned tier with no runner registered from the file is withdrawn");
    assert_eq!(deploy(&host, "pin:fresh", t.media, t.new_src), 415);
    assert_eq!(invoke(&host, "pin:old"), (200, "old:x".to_string()), "a deployed verb keeps running");
}

fn js_pinned_runner_that_fails_to_register_withdraws_the_tier() {
    if let Some(p) = runner_or_skip(&JS) {
        withdrawn_by_unregistrable_runner(&JS, p, true);
    }
}

fn py_pinned_runner_that_fails_to_register_withdraws_the_tier() {
    if let Some(p) = runner_or_skip(&PY) {
        withdrawn_by_unregistrable_runner(&PY, p, true);
    }
}

fn js_pinned_runner_file_absent_withdraws_the_tier() {
    if let Some(p) = runner_or_skip(&JS) {
        withdrawn_by_unregistrable_runner(&JS, p, false);
    }
}

fn py_pinned_runner_file_absent_withdraws_the_tier() {
    if let Some(p) = runner_or_skip(&PY) {
        withdrawn_by_unregistrable_runner(&PY, p, false);
    }
}

fn policy_write_on_withdrawn_tier(t: &Tier, runner: PathBuf, isolation: Option<&str>) {
    let data = tempfile::tempdir().unwrap();
    let runner_s = runner.to_string_lossy().into_owned();
    let mut env1 = vec![(t.runner_env, runner_s.as_str())];
    if let Some(i) = isolation {
        env1.push(("RESTACT_ISOLATION", i));
    }
    {
        let host = HostProc::start_in(data.path(), &env1);
        assert_eq!(deploy(&host, "pol:old", t.media, t.old_src), 201);
    }
    let wrong = "0".repeat(64);
    let mut env2 = env1.clone();
    env2.push((t.pin_env, wrong.as_str()));
    let host = HostProc::start_in(data.path(), &env2);
    assert!(!offers(&host, t.media));

    let url = format!("{}/act/pol:old/policy", host.base);
    let mut pol: serde_json::Value =
        serde_json::from_str(&http().get(&url).call().unwrap().into_body().read_to_string().unwrap()).unwrap();
    pol["write"] = serde_json::json!(["owner", "sub:bob"]);
    let put = status_of(http().put(&url).header("Content-Type", "application/json").send(&pol.to_string()));
    assert_eq!(
        put,
        204,
        "a policy-only write to a running verb succeeds on a withdrawn tier; stderr:\n{}",
        host.stderr_text()
    );
    let after = http().get(&url).call().unwrap().into_body().read_to_string().unwrap();
    assert!(after.contains("sub:bob"), "the new policy took effect: {after}");
    assert_eq!(invoke(&host, "pol:old"), (200, "old:x".to_string()), "the verb still runs after the policy write");
    assert_eq!(
        deploy(&host, "pol:old", t.media, t.new_src),
        415,
        "a code redeploy of the withdrawn tier is still refused"
    );
}

fn js_policy_write_succeeds_on_a_withdrawn_tier_in_process() {
    if let Some(p) = runner_or_skip(&JS) {
        policy_write_on_withdrawn_tier(&JS, p, None);
    }
}

fn js_policy_write_succeeds_on_a_withdrawn_tier_under_process_isolation() {
    if let Some(p) = runner_or_skip(&JS) {
        policy_write_on_withdrawn_tier(&JS, p, Some("process"));
    }
}

fn py_policy_write_succeeds_on_a_withdrawn_tier_in_process() {
    if let Some(p) = runner_or_skip(&PY) {
        policy_write_on_withdrawn_tier(&PY, p, None);
    }
}

fn a_non_boolean_disable_events_value_refuses_boot() {
    let (log, status) = spawn_expect_exit(&[("RESTACT_DISABLE_EVENTS", "maybe")], Duration::from_secs(60));
    let st = status.expect("the host must exit rather than serve");
    assert!(!st.success(), "boot must be refused: {log}");
    assert!(log.contains("RESTACT_DISABLE_EVENTS"), "the refusal names the variable: {log}");
}

#[test]
fn oss2_discovery_fixes_batch_01() {
    batch!(
        js_pinned_runner_that_fails_to_register_withdraws_the_tier,
        py_pinned_runner_that_fails_to_register_withdraws_the_tier,
        js_pinned_runner_file_absent_withdraws_the_tier,
    );
}

#[test]
fn oss2_discovery_fixes_batch_02() {
    batch!(
        py_pinned_runner_file_absent_withdraws_the_tier,
        js_policy_write_succeeds_on_a_withdrawn_tier_in_process,
        js_policy_write_succeeds_on_a_withdrawn_tier_under_process_isolation,
    );
}

#[test]
fn oss2_discovery_fixes_batch_03() {
    batch!(py_policy_write_succeeds_on_a_withdrawn_tier_in_process, a_non_boolean_disable_events_value_refuses_boot,);
}
