//! restact#221 step 1 - an unknown top-level `$policy` member must be refused with
//! `400 invalid-input`, never accepted and silently ignored (that fails open on
//! what the policy author meant: a `deny` list, a typo, the `rules` form).
//! Known members (`read`/`write`/`delete`/`inherit`) still round-trip.
//!
//! The data-plane `PUT` is the only write path that accepts a `$policy`: a bare
//! `PATCH` is accessor-dispatched (`:set`/`:update`) and a verb's `set`/`set-at`
//! rejects every reserved name, so neither can carry one. Spawns the REAL
//! `restactd` binary under both executor backends.
//!
//! Run with `cargo test -p restactd --test boot_config -- policy_unknown_member_boot::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

fn runner_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn spawn(data: &std::path::Path, isolation: Option<&str>) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    if runner_path().exists() {
        c.env("RESTACT_JS_RUNNER_WASM", runner_path());
    }
    for v in [
        "RESTACT_JWT_SECRET",
        "RESTACT_TRUSTED_IDENTITY_HEADER",
        "RESTACT_OIDC_ISSUER",
        "RESTACT_DATABASE_URL",
        "RESTACT_ISOLATION",
    ] {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data);
    // Folder rules on, so a stored `inherit` is accepted.
    c.env("RESTACT_POLICY_INHERITANCE", "1");
    if let Some(i) = isolation {
        c.env("RESTACT_ISOLATION", i);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&c, &shared_compile_cache::env_runners(&c));
    (c.spawn_owned().expect("spawn restactd"), warm)
}

fn drain(mut stream: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
    http_ct(port, method, path, "application/json", body)
}

fn http_ct(port: u16, method: &str, path: &str, ctype: &str, body: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

/// Kills the host on drop, so a failing assertion cannot leak a process.
struct Guard(KillOnDrop, Vec<std::thread::JoinHandle<()>>);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        for j in self.1.drain(..) {
            let _ = j.join();
        }
    }
}

/// Run `f` against a fresh host under `isolation`, then stop it.
fn with_host(isolation: Option<&str>, f: impl FnOnce(u16)) {
    let data = private_tempdir::private_tempdir();
    let (mut child, warm) = spawn(data.path(), isolation);
    let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    warm.warmed(&String::from_utf8_lossy(&stdout.lock().expect("log")));
    let _guard = Guard(child, vec![r1, r2]);
    f(port);
}

fn backends() -> [(&'static str, Option<&'static str>); 2] {
    [("in-process", None), ("process", Some("process"))]
}

/// Each of these carries a top-level member the policy shape does not define.
const UNKNOWN: &[(&str, &str)] = &[
    ("deny list", r#"{"read":["public"],"deny":["sub:mallory"]}"#),
    ("typo", r#"{"raed":["owner"]}"#),
    ("typo beside a valid member", r#"{"read":["owner"],"wirte":["owner"]}"#),
    ("rules form", r#"{"read":["public"],"rules":[{"effect":"allow","subject":"owner","action":"read"}]}"#),
    ("deny-only", r#"{"deny":["public"]}"#),
    ("hostile member name", "{\"read\":[\"owner\"],\"x\\n<script>\":1}"),
    // restactd#863: U+0000 is refused by the body parser (its own rule), not by the unknown-member rule.
    ("U+0000 member name", "{\"read\":[\"owner\"],\"x\\u0000\":1}"),
];

fn an_unknown_policy_member_is_refused_and_nothing_is_stored() {
    for (b, iso) in backends() {
        with_host(iso, |port| {
            for (i, (what, policy)) in UNKNOWN.iter().enumerate() {
                let obj = format!("/act/pol/u{i}");
                let (s, body) = http(port, "PUT", &obj, &format!(r#"{{"k":"v","$policy":{policy}}}"#));
                assert_eq!(s, 400, "[{b}] {what}: unknown member must be 400, got {s}: {body}");
                let v: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or_else(|e| panic!("[{b}] {what}: problem JSON ({e}): {body}"));
                assert_eq!(v["restact_code"], "invalid-input", "[{b}] {what}: {body}");
                let detail = v["detail"].as_str().unwrap_or_default();
                assert!(
                    !detail.chars().any(char::is_control),
                    "[{b}] {what}: detail must carry no control characters: {detail:?}"
                );
                if *what != "U+0000 member name" {
                    assert!(detail.contains("unknown member"), "[{b}] {what}: refused for the member: {detail:?}");
                }
                // The refused write must leave no object behind (the intercept: the
                // control below proves GET reaches stored objects).
                let (g, gb) = http(port, "GET", &obj, "");
                assert_eq!(g, 404, "[{b}] {what}: a refused PUT stores nothing: {gb}");
            }
            // Control: the same object with a known-only policy is accepted, so the
            // 404s above mean "refused", not "route broken".
            let (s, body) = http(port, "PUT", "/act/pol/ok", r#"{"k":"v","$policy":{"read":["public"]}}"#);
            assert!(s == 200 || s == 201 || s == 204, "[{b}] control: {s} {body}");
            assert_eq!(http(port, "GET", "/act/pol/ok", "").0, 200, "[{b}] control read");
        });
    }
}

fn known_policy_members_still_round_trip() {
    for (b, iso) in backends() {
        with_host(iso, |port| {
            let policy = r#"{"inherit":true,"read":["public"],"write":["owner"],"delete":["owner"]}"#;
            let (s, body) = http(port, "PUT", "/act/pol/known", &format!(r#"{{"k":"v","$policy":{policy}}}"#));
            assert!(s == 200 || s == 201 || s == 204, "[{b}] {s} {body}");
            let (s, raw) = http(port, "GET", "/act/pol/known?meta=policy&raw=1", "");
            assert_eq!(s, 200, "[{b}] {raw}");
            let v: serde_json::Value = serde_json::from_str(&raw).expect("policy JSON");
            let text = v.to_string();
            for want in ["inherit", "public", "owner"] {
                assert!(text.contains(want), "[{b}] raw policy keeps `{want}`: {text}");
            }
        });
    }
}

/// The triage flagged that a `$policy` in the canonical `rules` form parses as
/// all-defaults today. Pin the observable harm: the write is accepted, and the
/// object's policy is the default (nothing the author wrote constrains it).
/// After the fix the write is a 400 (covered above), so this is the repro.
fn a_rules_form_policy_is_not_silently_accepted_as_all_defaults() {
    with_host(None, |port| {
        let (s, body) = http(
            port,
            "PUT",
            "/act/pol/rules",
            r#"{"k":"v","$policy":{"read":["public"],"rules":[{"effect":"deny","subject":"public","action":"read"}]}}"#,
        );
        assert_eq!(
            s, 400,
            "a `rules` policy the host cannot honour must be refused, not stored as defaults: {s} {body}"
        );
        assert!(body.contains("unknown member"), "refused for the member: {body}");
    });
}

/// The verb-policy write (`PUT /act/<verb>/policy`) has the same fail-open: an
/// unknown member (`deny`, `rules`, a typo) is ignored and the rest applied.
/// It must be `400 invalid-input` and leave the stored policy untouched; the
/// known members (`read`/`execute`/`write`, and a restated `owner`) still apply.
fn an_unknown_verb_policy_member_is_refused_and_the_policy_is_unchanged() {
    if !runner_path().exists() {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm is missing (build it with scripts/build-js-runner.sh)");
        }
        eprintln!("SKIP: js_runner.wasm missing");
        return;
    }
    for (b, iso) in backends() {
        with_host(iso, |port| {
            let (s, body) = http_ct(
                port,
                "POST",
                "/act/modules?verb=polv:op&kind=action&lang=text/javascript&wall_ms=30000",
                "text/javascript",
                r#"function invoke(i){ return "ok"; }"#,
            );
            assert_eq!(s, 201, "[{b}] deploy the verb: {body}");
            let (s, before) = http(port, "GET", "/act/polv:op/policy", "");
            assert_eq!(s, 200, "[{b}] control: policy readable: {before}");
            let bad: &[(&str, &str)] = &[
                ("deny list", r#"{"execute":"owner","deny":["sub:mallory"]}"#),
                ("typo", r#"{"exceute":"owner"}"#),
                ("array body", r#"["owner"]"#),
                ("string body", r#""owner""#),
                ("rules form", r#"{"rules":[{"effect":"allow","subject":"owner","action":"execute"}]}"#),
                ("hostile member name", "{\"execute\":\"owner\",\"x\\n<script>\":1}"),
                // restactd#863: refused by the body parser (its own rule), not by the unknown-member rule.
                ("U+0000 member name", "{\"execute\":\"owner\",\"x\\u0000\":1}"),
            ];
            for (what, body) in bad {
                let (s, resp) = http(port, "PUT", "/act/polv:op/policy", body);
                assert_eq!(s, 400, "[{b}] {what}: {s} {resp}");
                let v: serde_json::Value =
                    serde_json::from_str(&resp).unwrap_or_else(|e| panic!("[{b}] {what}: problem JSON ({e}): {resp}"));
                assert_eq!(v["restact_code"], "invalid-input", "[{b}] {what}: {resp}");
                let detail = v["detail"].as_str().unwrap_or_default();
                assert!(
                    !detail.chars().any(char::is_control),
                    "[{b}] {what}: detail has control characters: {detail:?}"
                );
                let (_, after) = http(port, "GET", "/act/polv:op/policy", "");
                assert_eq!(
                    after, before,
                    "[{b}] {what}: a refused body must change nothing (including its known members)"
                );
            }
            // Known members still apply.
            let (s, resp) = http(port, "PUT", "/act/polv:op/policy", r#"{"execute":"public"}"#);
            assert_eq!(s, 204, "[{b}] known member: {resp}");
            let (_, after) = http(port, "GET", "/act/polv:op/policy", "");
            assert_ne!(after, before, "[{b}] the known-member write must apply");
        });
    }
}

#[test]
fn policy_unknown_member_boot_batch_01() {
    batch!(
        an_unknown_policy_member_is_refused_and_nothing_is_stored,
        known_policy_members_still_round_trip,
        a_rules_form_policy_is_not_silently_accepted_as_all_defaults,
        an_unknown_verb_policy_member_is_refused_and_the_policy_is_unchanged,
    );
}
