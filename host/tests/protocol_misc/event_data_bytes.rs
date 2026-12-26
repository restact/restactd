//! restact#645: event data the host keeps in memory is bounded in bytes. `event.publish` refuses an
//! event whose data, after the host adds `$publisher`, exceeds a per-event cap, with `payload-too-large` (413), not
//! the object capability's `object-too-large`. Both bounds are environment variables that
//! refuse a zero or non-numeric value at boot.
//!
//! Black-box over the real binary and the JS tier on BOTH executor backends. The in-crate halves are
//! `events.rs` (ring eviction by bytes) and `publish_integrity_tests.rs` (native verbs).
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --test protocol_misc -- event_data_bytes::`.

use crate::c7a_host;

use c7a_host::HostProc;
use serde_json::Value;
use std::time::Duration;

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

const PUB: &str = r#"function invoke(i){ var a = JSON.parse(i); publish(a.t, a.n, a.d); return "published"; }"#;
const TOPIC: &str = "evt645/t";

fn start(isolation: bool, extra: &[(&str, &str)]) -> Option<HostProc> {
    let runner = c7a_host::require_js_runner()?;
    let runner = runner.to_string_lossy().into_owned();
    let mut env = vec![("RESTACT_JS_RUNNER_WASM", runner.as_str())];
    if isolation {
        env.push(("RESTACT_ISOLATION", "process"));
    }
    env.extend_from_slice(extra);
    Some(HostProc::start(&env))
}

fn setup(host: &HostProc) {
    assert_eq!(host.put(&format!("/act/{TOPIC}"), r#"{"k":"v"}"#), 201);
    let r = http()
        .post(&format!("{}/act/modules", host.base))
        .header("Content-Type", "text/javascript")
        .query("verb", "evt645:pub")
        .query("kind", "action")
        .query("lang", "text/javascript")
        // A publisher holds `event` only when the deployment names it.
        .query("event", "allow")
        .query("wall_ms", "30000")
        .send(PUB);
    assert_eq!(c7a_host::status_of(r), 201);
}

fn publish(host: &HostProc, name: &str, data: &str) -> (u16, String) {
    let body = serde_json::json!({ "t": TOPIC, "n": name, "d": data }).to_string();
    match http().post(&format!("{}/act/evt645:pub", host.base)).send(body) {
        Ok(mut r) => {
            let code = r.status().as_u16();
            let v: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap_or_default()).unwrap_or_default();
            (code, v["restact_code"].as_str().unwrap_or("").to_string())
        }
        Err(e) => panic!("request failed: {e}"),
    }
}

fn blob(n: usize) -> String {
    format!(r#"{{"p":"{}"}}"#, "x".repeat(n))
}

/// The topic's SSE replay, as the raw text up to a short read deadline.
fn replay_names(host: &HostProc) -> Vec<String> {
    let r = http()
        .get(&format!("{}/act/{TOPIC}", host.base))
        .header("Accept", "text/event-stream")
        .config()
        .timeout_global(Some(Duration::from_secs(2)))
        .build()
        .call();
    let mut text = String::new();
    if let Ok(mut r) = r {
        use std::io::Read;
        let mut buf = [0u8; 8192];
        let mut rd = r.body_mut().as_reader();
        while let Ok(n) = rd.read(&mut buf) {
            if n == 0 {
                break;
            }
            text.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    }
    text.lines().filter_map(|l| l.strip_prefix("event:")).map(|s| s.trim().to_string()).collect()
}

macro_rules! both_backends {
    ($name:ident, $body:ident) => {
        #[test]
        fn $name() {
            crate::batch::each(&[false, true], |isolation| $body(isolation));
        }
    };
}

fn default_cap(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    setup(&host);
    // Just under the default cap (about 64 KiB) is accepted: the stamp is a few dozen bytes.
    assert_eq!(publish(&host, "under", &blob(60 * 1024)), (200, String::new()), "isolation={isolation}");
    // Over it is refused with payload-too-large.
    assert_eq!(
        publish(&host, "over", &blob(70 * 1024)),
        (413, "payload-too-large".to_string()),
        "an over-cap event is refused as payload-too-large (isolation={isolation})"
    );
    assert_eq!(publish(&host, "done", "{}"), (200, String::new()));
    let names = replay_names(&host);
    assert!(names.contains(&"under".to_string()), "the intercept fired on a live stream: {names:?}");
    assert!(names.contains(&"done".to_string()), "{names:?}");
    assert!(!names.contains(&"over".to_string()), "the refused event reached subscribers: {names:?}");
}
both_backends!(default_cap_refuses_over_and_accepts_under, default_cap);

/// The cap counts the data AFTER the host adds `$publisher`: a payload that fits by itself but not
/// with the stamp is refused.
fn cap_counts_the_stamp(isolation: bool) {
    let Some(host) = start(isolation, &[("RESTACT_EVENT_MAX_DATA_BYTES", "1024")]) else { return };
    setup(&host);
    let stamp_room = br#"{"$publisher":{"kind":"verb","verb":"evt645:pub"},"p":""}"#.len();
    // Control: exactly fills the cap once stamped.
    let fits = blob(1024 - stamp_room);
    assert_eq!(publish(&host, "fits", &fits), (200, String::new()), "isolation={isolation}");
    // The payload alone is under 1024 bytes, the stamped event is over.
    let tipped = blob(1024 - stamp_room + 1);
    assert!(tipped.len() < 1024);
    assert_eq!(publish(&host, "tipped", &tipped), (413, "payload-too-large".to_string()), "isolation={isolation}");
    let names = replay_names(&host);
    assert!(names.contains(&"fits".to_string()), "{names:?}");
    assert!(!names.contains(&"tipped".to_string()), "{names:?}");
}
both_backends!(cap_counts_the_host_stamp, cap_counts_the_stamp);

/// The env var is honoured: a raised cap admits what the default refuses.
fn raised_cap(isolation: bool) {
    let Some(host) = start(isolation, &[("RESTACT_EVENT_MAX_DATA_BYTES", "262144")]) else { return };
    setup(&host);
    assert_eq!(publish(&host, "big", &blob(200 * 1024)), (200, String::new()), "isolation={isolation}");
    assert_eq!(publish(&host, "huge", &blob(300 * 1024)).1, "payload-too-large");
}
both_backends!(raised_cap_is_honoured, raised_cap);

#[test]
fn zero_or_garbage_event_bounds_refuse_boot() {
    for var in ["RESTACT_EVENT_MAX_DATA_BYTES", "RESTACT_EVENT_RING_MAX_BYTES"] {
        for bad in ["0", "abc", "-1", "1.5", ""] {
            let (stderr, status) = c7a_host::spawn_expect_exit(&[(var, bad)], Duration::from_secs(20));
            let status =
                status.unwrap_or_else(|| panic!("{var}={bad:?} must refuse boot, not serve; stderr:\n{stderr}"));
            assert!(!status.success(), "{var}={bad:?} must exit non-zero; stderr:\n{stderr}");
            assert!(stderr.contains(var), "{var}={bad:?}: stderr must name the variable:\n{stderr}");
        }
    }
}

#[test]
fn valid_event_bounds_boot() {
    // Control for the refusals above: a sane value boots (the process is still running at the deadline).
    let (stderr, status) = c7a_host::spawn_expect_exit(
        &[("RESTACT_EVENT_MAX_DATA_BYTES", "32768"), ("RESTACT_EVENT_RING_MAX_BYTES", "1048576")],
        Duration::from_secs(3),
    );
    assert!(status.is_none(), "valid bounds must boot; stderr:\n{stderr}");
}

/// A resume whose `Last-Event-ID` predates the oldest retained event starts with a `gap` frame
/// carrying the host stamp and the number of evicted events; a fresh subscribe gets none.
fn gap_on_resume(isolation: bool) {
    let Some(host) = start(isolation, &[("RESTACT_EVENT_RING_MAX_BYTES", "262144")]) else { return };
    setup(&host);
    for i in 0..12 {
        assert_eq!(publish(&host, &format!("e{i}"), &blob(60 * 1024)).0, 200, "isolation={isolation}");
    }
    let sse = |last: Option<&str>| -> String {
        let mut req = http().get(&format!("{}/act/{TOPIC}", host.base)).header("Accept", "text/event-stream");
        if let Some(l) = last {
            req = req.header("Last-Event-ID", l);
        }
        let mut text = String::new();
        if let Ok(mut r) = req.config().timeout_global(Some(Duration::from_secs(2))).build().call() {
            use std::io::Read;
            let mut buf = [0u8; 8192];
            let mut rd = r.body_mut().as_reader();
            while let Ok(n) = rd.read(&mut buf) {
                if n == 0 {
                    break;
                }
                text.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }
        text
    };
    let names = |t: &str| -> Vec<String> {
        t.lines().filter_map(|l| l.strip_prefix("event:")).map(|s| s.trim().to_string()).collect()
    };
    let fresh = sse(None);
    assert!(!names(&fresh).contains(&"gap".to_string()), "a fresh subscriber gets no gap: {:?}", names(&fresh));
    let first_id: String = fresh.lines().find_map(|l| l.strip_prefix("id:")).unwrap().trim().to_string();
    assert_ne!(first_id, "1", "premise: the oldest events were evicted");
    let resumed = sse(Some("1"));
    let n = names(&resumed);
    assert_eq!(n.first().map(String::as_str), Some("gap"), "the gap leads the replay: {n:?}");
    let data = resumed.lines().find_map(|l| l.strip_prefix("data:")).unwrap();
    let v: Value = serde_json::from_str(data.trim()).unwrap();
    assert_eq!(v["$publisher"]["kind"], "host");
    assert!(v.get("missed").is_none(), "no gap carries a count: {v}");
}
both_backends!(resume_behind_the_ring_gets_a_gap_frame, gap_on_resume);

const LOOP: &str = r#"function invoke(i){ var a = JSON.parse(i); var d = "{\"p\":\"" + "x".repeat(a.n) + "\"}"; for (var k = 0; k < a.k; k++) { publish(a.t, "e" + k, d); } return "ok"; }"#;

fn setup_loop(host: &HostProc) {
    let r = http()
        .post(&format!("{}/act/modules", host.base))
        .header("Content-Type", "text/javascript")
        .query("verb", "evt645:loop")
        .query("kind", "action")
        .query("lang", "text/javascript")
        // A publisher holds `event` only when the deployment names it.
        .query("event", "allow")
        .query("wall_ms", "30000")
        .query("fuel", "100000000000")
        .query("mem_mb", "256")
        .send(LOOP);
    assert_eq!(c7a_host::status_of(r), 201);
}

fn run_loop(host: &HostProc, topic: &str, k: u32, n: usize) -> (u16, String) {
    let body = serde_json::json!({ "t": topic, "k": k, "n": n }).to_string();
    match http().post(&format!("{}/act/evt645:loop", host.base)).send(body) {
        Ok(mut r) => {
            let code = r.status().as_u16();
            let v: Value = serde_json::from_str(&r.body_mut().read_to_string().unwrap_or_default()).unwrap_or_default();
            (code, v["restact_code"].as_str().unwrap_or("").to_string())
        }
        Err(e) => panic!("request failed: {e}"),
    }
}

/// One invocation may publish at most the ring budget in total, on both backends: a publish that would
/// cross it is refused and not stored.
fn invocation_total(isolation: bool) {
    let Some(host) = start(isolation, &[("RESTACT_EVENT_RING_MAX_BYTES", "262144")]) else { return };
    setup(&host);
    setup_loop(&host);
    assert_eq!(run_loop(&host, TOPIC, 3, 60 * 1024), (200, String::new()), "within the total (isolation={isolation})");
    let (code, rc) = run_loop(&host, TOPIC, 3000, 60 * 1024);
    assert_eq!((code, rc.as_str()), (413, "payload-too-large"), "isolation={isolation}");
    let names = replay_names(&host);
    assert!(
        names.len() <= 4,
        "the topic retains at most its ring budget: {} events (isolation={isolation})",
        names.len()
    );
}
both_backends!(an_invocations_published_total_is_bounded, invocation_total);

fn long_topic(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    setup(&host);
    setup_loop(&host);
    let ok = format!("evt645/{}", "t".repeat(1024 - "evt645/".len()));
    assert_eq!(host.put(&format!("/act/{ok}"), r#"{"k":"v"}"#), 201);
    assert_eq!(
        run_loop(&host, &ok, 1, 8),
        (200, String::new()),
        "a 1024-byte topic is accepted (isolation={isolation})"
    );
    let over = format!("{ok}t");
    assert_eq!(run_loop(&host, &over, 1, 8), (422, "invalid-input".to_string()), "isolation={isolation}");
}
both_backends!(a_topic_over_1024_bytes_is_refused, long_topic);

#[test]
fn zero_or_garbage_total_bound_refuses_boot() {
    for bad in ["0", "abc", "-1", "1.5", ""] {
        let (stderr, status) =
            c7a_host::spawn_expect_exit(&[("RESTACT_EVENT_TOTAL_MAX_BYTES", bad)], Duration::from_secs(20));
        let status = status.unwrap_or_else(|| panic!("{bad:?} must refuse boot; stderr:\n{stderr}"));
        assert!(!status.success());
        assert!(stderr.contains("RESTACT_EVENT_TOTAL_MAX_BYTES"), "{bad:?}: {stderr}");
    }
}

const CHAIN: &str = r#"function invoke(i){ var a = JSON.parse(i); var d = "{\"p\":\"" + "x".repeat(a.n) + "\"}"; for (var k = 0; k < a.k; k++) { publish(a.t, "v" + k, d); } obj.setAt("evt645hk", "a", String(a.v)); return "ok"; }"#;
const HOOK: &str = r#"function invoke(i){ var d = "{\"p\":\"" + "x".repeat(61440) + "\"}"; for (var k = 0; k < 3; k++) { publish("evt645/t", "h" + k, d); } return "ok"; }"#;

fn deploy(host: &HostProc, verb: &str, code: &str) {
    let r = http()
        .post(&format!("{}/act/modules", host.base))
        .header("Content-Type", "text/javascript")
        .query("verb", verb)
        .query("kind", "action")
        .query("lang", "text/javascript")
        // A publisher holds `event` only when the deployment names it.
        .query("event", "allow")
        .query("wall_ms", "30000")
        .query("fuel", "100000000000")
        .query("mem_mb", "256")
        .send(code);
    assert_eq!(c7a_host::status_of(r), 201, "{verb}");
}

/// A verb and the lifecycle hook its write fires answer to ONE total, the same on both backends.
fn hook_shares_the_total(isolation: bool) {
    let Some(host) = start(isolation, &[("RESTACT_EVENT_RING_MAX_BYTES", "262144")]) else { return };
    setup(&host);
    assert_eq!(host.put("/act/evt645hk", r#"{"a":"0"}"#), 201);
    deploy(&host, "evt645:chain", CHAIN);
    deploy(&host, "evt645hk:onChange", HOOK);
    let body = serde_json::json!({ "t": TOPIC, "k": 3, "n": 61440, "v": 1 }).to_string();
    let r = http().post(&format!("{}/act/evt645:chain", host.base)).send(body);
    assert_eq!(c7a_host::status_of(r), 200, "isolation={isolation}");
    let names = replay_names(&host);
    let verb = names.iter().filter(|n| n.starts_with('v')).count();
    let hook = names.iter().filter(|n| n.starts_with('h')).count();
    assert_eq!(verb, 3, "the verb's own events fit the total: {names:?} (isolation={isolation})");
    assert!(
        hook <= 1,
        "the hook shares the verb's total, so most of its events are refused: {names:?} (isolation={isolation})"
    );
}
both_backends!(a_hook_shares_its_invocations_published_total, hook_shares_the_total);

const FILL_THEN_WRITE: &str = r#"function invoke(i){ var sent = 0; var sizes = [4096, 1024, 256, 64, 8, 0]; for (var s = 0; s < sizes.length; s++) { var d = sizes[s] ? "{\"p\":\"" + "x".repeat(sizes[s]) + "\"}" : "{}"; for (;;) { try { publish("evt645/p", "e", d); sent++; } catch (e) { break; } } } obj.set("n", "1"); return String(sent); }"#;

/// The host's own lifecycle events are not the verb's to spend: a verb that has used its whole publish
/// total still has its object write announced, on both backends.
fn lifecycle_event_survives_a_full_total(isolation: bool) {
    let Some(host) =
        start(isolation, &[("RESTACT_EVENT_RING_MAX_BYTES", "65536"), ("RESTACT_EVENT_MAX_DATA_BYTES", "32768")])
    else {
        return;
    };
    setup(&host);
    assert_eq!(host.put("/act/evt645/p", r#"{"k":"v"}"#), 201);
    deploy(&host, "evt645/t:fill", FILL_THEN_WRITE);
    let mut r = http().post(&format!("{}/act/evt645/t:fill", host.base)).send("{}").expect("response");
    assert_eq!(r.status().as_u16(), 200, "isolation={isolation}");
    // The verb stops at any refusal, so the count shows it was the full total that stopped it.
    let sent: usize = r.body_mut().read_to_string().unwrap_or_default().trim().parse().expect("a count");
    assert!(sent > 6, "the verb filled its total: {sent} events (isolation={isolation})");
    let names = replay_names(&host);
    assert!(
        names.iter().any(|n| n == "onChange"),
        "the write's onChange is on the stream: {names:?} (isolation={isolation})"
    );
}
both_backends!(a_full_publish_total_does_not_swallow_the_lifecycle_event, lifecycle_event_survives_a_full_total);

const WORKER_ERR: &str = r#"function invoke(i){ throw new Error("y".repeat(20000)); }"#;

/// A verb's error detail is cut before it leaves the worker (the real worker path).
fn long_error_detail_is_cut(isolation: bool) {
    let Some(host) = start(isolation, &[]) else { return };
    setup(&host);
    deploy(&host, "evt645:boom", WORKER_ERR);
    let mut r = http().post(&format!("{}/act/evt645:boom", host.base)).send("{}").expect("response");
    let body = r.body_mut().read_to_string().unwrap_or_default();
    assert!(r.status().as_u16() >= 400);
    if isolation {
        assert!(body.len() < 6000, "the worker cut the detail: {} bytes", body.len());
    }
}
both_backends!(a_workers_error_detail_is_cut_to_a_fixed_size, long_error_detail_is_cut);
