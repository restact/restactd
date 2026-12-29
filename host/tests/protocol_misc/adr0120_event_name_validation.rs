//! restact#408 / ADR-0120 D2 (tests first): an event name is 1-128 bytes with no control
//! characters; `event.publish` from a wasm verb refuses anything else with
//! `invalid-input` (HTTP 422 through the verb error mapping). Black-box over the real binary and the JS tier, on BOTH
//! executor backends (in-process and `RESTACT_ISOLATION=process`, whose captured events
//! the parent republishes). Also pins the end-to-end symptom: an open SSE client on the
//! topic still receives a following good event.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --test protocol_misc -- adr0120_event_name_validation::`.

/// The test client: 4xx/5xx come back as ordinary responses (ureq 3 would otherwise turn them
/// into an `Err` that drops the body), and no proxy variable is honoured.
fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

use crate::c7a_host;

use c7a_host::HostProc;
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

const TOPIC: &str = "evt408/t";
// The verb publishes the JSON-string body as the event name on TOPIC.
const VERB: &str = r#"function invoke(i){ publish("evt408/t", JSON.parse(i), "{}"); return "published"; }"#;

fn start(isolation: bool) -> Option<HostProc> {
    let runner = c7a_host::require_js_runner()?;
    let runner = runner.to_string_lossy().into_owned();
    let mut env = vec![("RESTACT_JS_RUNNER_WASM", runner.as_str())];
    if isolation {
        env.push(("RESTACT_ISOLATION", "process"));
    }
    let host = HostProc::start(&env);
    assert_eq!(
        c7a_host::status_of(
            http()
                .put(&format!("{}/act/{TOPIC}", host.base))
                .header("Content-Type", "application/json")
                .send(r#"{"k":"v"}"#)
        ),
        201
    );
    assert_eq!(host.deploy_js("evt408:pub", "action", VERB), 201);
    Some(host)
}

fn publish(host: &HostProc, name: &str) -> u16 {
    c7a_host::status_of(
        http().post(&format!("{}/act/evt408:pub", host.base)).send(&serde_json::to_string(name).unwrap()),
    )
}

/// Status and the problem body's `restact_code` for a publish attempt.
fn publish_body(host: &HostProc, name: &str) -> (u16, String) {
    match http().post(&format!("{}/act/evt408:pub", host.base)).send(&serde_json::to_string(name).unwrap()) {
        Ok(mut r) => {
            let code = r.status().as_u16();
            let v: serde_json::Value =
                serde_json::from_str(&r.body_mut().read_to_string().unwrap_or_default()).unwrap_or_default();
            (code, v["restact_code"].as_str().unwrap_or("").to_string())
        }
        Err(e) => panic!("request failed: {e}"),
    }
}

fn names_refused(isolation: bool) {
    let Some(host) = start(isolation) else { return };
    // Positive control: the plumbing reaches event.publish and a valid name works.
    assert_eq!(publish(&host, "ok-name"), 200, "valid name publishes");
    assert_eq!(publish(&host, &"a".repeat(128)), 200, "128 bytes is allowed");
    assert_eq!(publish(&host, "a\u{85}b"), 200, "C1 controls are allowed");
    for (label, bad) in [
        ("LF", "x\ny".to_string()),
        ("CR", "x\ry".to_string()),
        ("empty", String::new()),
        ("129 bytes", "a".repeat(129)),
        ("NUL", "\u{0}".to_string()),
        ("DEL", "a\u{7f}b".to_string()),
    ] {
        // The publish fails `invalid-input`, which the verb surfaces as 422 through the draft's Errors mapping.
        let (status, code) = publish_body(&host, &bad);
        assert_eq!(status, 422, "a {label} event name must be refused as invalid-input (isolation={isolation})");
        assert_eq!(code, "invalid-input", "a {label} event name: wrong problem code (isolation={isolation})");
    }
}

fn wasm_publish_refuses_malformed_event_names_in_process() {
    names_refused(false);
}

fn wasm_publish_refuses_malformed_event_names_under_process_isolation() {
    names_refused(true);
}

/// The symptom: after a verb tries to publish a poisoned name, an SSE client on the topic
/// (attached before AND after) still receives the following good event.
fn stream_survives(isolation: bool) {
    let Some(host) = start(isolation) else { return };
    let url = format!("{}/act/{TOPIC}", host.base);
    let open = || {
        let r = http()
            .get(&url)
            .header("Accept", "text/event-stream")
            .call()
            .unwrap_or_else(|e| panic!("subscribe: {e}\nhost stderr:\n{}", host.stderr_text()));
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in BufReader::new(r.into_body().into_reader()).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send("<<EOF>>".to_string());
        });
        rx
    };
    let before = open();
    let _ = publish(&host, "x\ny"); // refused or not, it must not poison the topic
    assert_eq!(publish(&host, "good-event"), 200);
    let after = open(); // reconnect: the replay ring re-serves whatever was retained
    for (label, rx) in [("attached before", &before), ("attached after", &after)] {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = String::new();
        let mut got = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(l) if l == "<<EOF>>" => {
                    panic!("{label}: the SSE stream ended before the good event (isolation={isolation}): {seen:?}")
                }
                Ok(l) => {
                    seen.push_str(&l);
                    seen.push('\n');
                    if l == "event: good-event" {
                        got = true;
                        break;
                    }
                }
                Err(_) => {}
            }
        }
        assert!(got, "{label}: the good event must arrive (isolation={isolation}): {seen:?}");
    }
}

fn sse_client_still_receives_a_good_event_after_a_poisoned_publish_in_process() {
    stream_survives(false);
}

fn sse_client_still_receives_a_good_event_after_a_poisoned_publish_under_process_isolation() {
    stream_survives(true);
}

#[test]
fn adr0120_event_name_validation_batch_01() {
    batch!(
        wasm_publish_refuses_malformed_event_names_in_process,
        wasm_publish_refuses_malformed_event_names_under_process_isolation,
        sse_client_still_receives_a_good_event_after_a_poisoned_publish_in_process,
    );
}

#[test]
fn adr0120_event_name_validation_batch_02() {
    batch!(sse_client_still_receives_a_good_event_after_a_poisoned_publish_under_process_isolation,);
}
