//! restact#469 - on a host with any authentication configured, a verb deployed at the
//! service root (`:name`, no object path) is operator-only, in every binding mode and
//! through every verb-defining route: `POST /act/modules`, `PUT /act/:name/code` and
//! `POST /act/:name/rollback`. The operator is the `RESTACT_ADMIN_RESET` subject; a
//! path-scoped sub-token never qualifies, even one the operator minted. With no
//! authentication the host is open and a root deploy is unchanged, and a verb bound
//! to an object the caller owns is unaffected.
//!
//! Spawns the REAL `restactd` binary under both executor backends.
//!
//! Run with `cargo test -p restactd --test boot_config -- root_deploy_operator_only_boot::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;

const OPERATOR: &str = "opsadmin";
const SRC_V1: &str = r#"function invoke(i){ return "first-version"; }"#;
const SRC_V2: &str = r#"function invoke(i){ return "second-version"; }"#;

fn secret() -> String {
    "q".repeat(40)
}

fn runner_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

/// False (after saying why) when the JS runner is not built; `RESTACT_REQUIRE_JS=1` makes that a failure.
fn have_runner() -> bool {
    if runner_path().exists() {
        return true;
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm is missing (build it with scripts/build-js-runner.sh)");
    }
    eprintln!("SKIP: js_runner.wasm missing");
    false
}

fn spawn(
    data: &std::path::Path,
    auth: bool,
    binding: Option<&str>,
    isolation: Option<&str>,
) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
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
        "RESTACT_OBJECT_BINDING",
        "RESTACT_ADMIN_RESET",
        "RESTACT_SUB_TOKENS",
    ] {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data);
    if auth {
        c.env("RESTACT_JWT_SECRET", secret()).env("RESTACT_ADMIN_RESET", format!("sub:{OPERATOR}"));
    }
    if let Some(b) = binding {
        c.env("RESTACT_OBJECT_BINDING", b);
    }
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

/// Kills the host on drop, so a failing assertion cannot leak a process holding the cargo lock.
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

fn with_host(auth: bool, binding: Option<&str>, isolation: Option<&str>, f: impl FnOnce(u16)) {
    let data = private_tempdir::private_tempdir();
    let (mut child, warm) = spawn(data.path(), auth, binding, isolation);
    let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let port = wait_for_bound_port(&mut child, &stdout, &stderr, Duration::from_secs(30));
    warm.warmed(&String::from_utf8_lossy(&stdout.lock().expect("log")));
    let _guard = Guard(child, vec![r1, r2]);
    f(port);
}

fn http(port: u16, method: &str, path: &str, bearer: Option<&str>, ctype: &str, body: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = bearer.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}Content-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

fn bearer(sub: &str) -> String {
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(serde_json::json!({"sub": sub, "exp": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400}).to_string());
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret().as_bytes()).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn backends() -> [(&'static str, Option<&'static str>); 2] {
    [("in-process", None), ("process", Some("process"))]
}

const MODES: [&str; 2] = ["implicit", "strict"];

fn deploy(port: u16, tok: Option<&str>, verb: &str, src: &str) -> (u16, String) {
    http(
        port,
        "POST",
        &format!("/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000"),
        tok,
        "text/javascript",
        src,
    )
}

fn put_code(port: u16, tok: Option<&str>, route: &str, src: &str) -> (u16, String) {
    http(port, "PUT", &format!("/act/{route}/code"), tok, "text/javascript", src)
}

/// `target` is the rollback body: a history entry's hash triple (see `history_target`).
fn rollback(port: u16, tok: Option<&str>, route: &str, target: &str) -> (u16, String) {
    http(port, "POST", &format!("/act/{route}/rollback"), tok, "application/json", target)
}

/// A well-formed rollback body naming no real version (a refusal must not depend on the body).
fn bogus_target() -> String {
    format!(r#"{{"sha256":"{}"}}"#, "0".repeat(64))
}

/// The operator's view of whether `route` has a deployed verb (the intercept: the same read
/// answers 200 once the operator deploys, so a 404 means "absent", not "route broken").
fn code_of(port: u16, route: &str) -> (u16, String) {
    http(port, "GET", &format!("/act/{route}/code"), Some(&bearer(OPERATOR)), "application/json", "")
}

fn assert_absent(b: &str, port: u16, route: &str, what: &str) {
    let (s, body) = code_of(port, route);
    assert_eq!(s, 404, "[{b}] {what}: nothing may be deployed at {route}: {s} {body}");
}

fn ok(s: u16) -> bool {
    s == 200 || s == 201 || s == 204
}

fn detail_of(b: &str, what: &str, body: &str) -> String {
    let v: serde_json::Value =
        serde_json::from_str(body).unwrap_or_else(|e| panic!("[{b}] {what}: problem JSON ({e}): {body}"));
    assert_eq!(v["restact_code"], "forbidden", "[{b}] {what}: {body}");
    v["detail"].as_str().unwrap_or_default().to_string()
}

fn a_non_operator_root_deploy_is_refused_on_all_three_routes_in_every_binding_mode() {
    if !have_runner() {
        return;
    }
    let alice = bearer("alice");
    for (b, iso) in backends() {
        for mode in MODES {
            let tag = format!("{b}/{mode}");
            with_host(true, Some(mode), iso, |port| {
                // The deploy path itself works for the operator, so the refusals below are the rule.
                let op = bearer(OPERATOR);
                let (s, body) = deploy(port, Some(&op), "%3Acontrol", SRC_V1);
                assert_eq!(s, 201, "[{tag}] control: the operator deploys a root verb: {body}");
                assert_eq!(code_of(port, ":control").0, 200, "[{tag}] control read");

                let (s, body) = deploy(port, Some(&alice), "%3Aping", SRC_V1);
                assert_eq!(s, 403, "[{tag}] POST /act/modules at root by a non-operator: {s} {body}");
                assert_absent(&tag, port, ":ping", "after POST /act/modules");

                let (s, body) = put_code(port, Some(&alice), ":ping", SRC_V1);
                assert_eq!(s, 403, "[{tag}] PUT /act/:ping/code by a non-operator: {s} {body}");
                assert_absent(&tag, port, ":ping", "after PUT code");

                let (s, body) = rollback(port, Some(&alice), ":ping", &bogus_target());
                assert_eq!(s, 403, "[{tag}] POST /act/:ping/rollback by a non-operator: {s} {body}");
                assert_absent(&tag, port, ":ping", "after rollback");

                // An anonymous caller on an auth host is refused too (401 or 403), and deploys nothing.
                let (s, body) = deploy(port, None, "%3Aping", SRC_V1);
                assert!(s == 401 || s == 403, "[{tag}] anonymous root deploy: {s} {body}");
                assert_absent(&tag, port, ":ping", "after anonymous POST");
            });
        }
    }
}

fn a_non_operator_cannot_replace_or_roll_back_an_operator_root_verb() {
    if !have_runner() {
        return;
    }
    let alice = bearer("alice");
    for (b, iso) in backends() {
        for mode in MODES {
            let tag = format!("{b}/{mode}");
            with_host(true, Some(mode), iso, |port| {
                let op = bearer(OPERATOR);
                let (s, body) = deploy(port, Some(&op), "%3Aping", SRC_V1);
                assert_eq!(s, 201, "[{tag}] operator deploy: {body}");
                let (s, body) = put_code(port, Some(&op), ":ping", SRC_V2);
                assert!(ok(s), "[{tag}] operator replace: {s} {body}");
                let (s, hist) = http(port, "GET", "/act/:ping/history", Some(&op), "application/json", "");
                assert_eq!(s, 200, "[{tag}] operator reads history: {hist}");
                let entry = serde_json::from_str::<serde_json::Value>(&hist)
                    .ok()
                    .and_then(|v| v.pointer("/history/0").cloned())
                    .unwrap_or_else(|| panic!("[{tag}] a superseded entry in history: {hist}"));
                let mut target = serde_json::json!({"sha256": entry["sha256"]});
                for k in ["sourceSha256", "sourceMediaType"] {
                    if !entry[k].is_null() {
                        target[k] = entry[k].clone();
                    }
                }
                let sha = target.to_string();

                let (s, body) = put_code(port, Some(&alice), ":ping", SRC_V1);
                assert_eq!(s, 403, "[{tag}] non-operator replace: {s} {body}");
                let (s, body) = rollback(port, Some(&alice), ":ping", &sha);
                assert_eq!(s, 403, "[{tag}] non-operator rollback: {s} {body}");
                let (s, body) = code_of(port, ":ping");
                assert_eq!(s, 200, "[{tag}] {body}");
                assert!(body.contains("second-version"), "[{tag}] the refused writes changed nothing: {body}");

                // The operator's own rollback works (the rule is who, not what).
                let (s, body) = rollback(port, Some(&op), ":ping", &sha);
                assert!(ok(s), "[{tag}] operator rollback: {s} {body}");
                let (_, body) = code_of(port, ":ping");
                assert!(body.contains("first-version"), "[{tag}] operator rollback applied: {body}");
            });
        }
    }
}

fn the_operator_can_deploy_a_root_verb_by_every_route() {
    if !have_runner() {
        return;
    }
    let op = bearer(OPERATOR);
    for (b, iso) in backends() {
        for mode in MODES {
            let tag = format!("{b}/{mode}");
            with_host(true, Some(mode), iso, |port| {
                let (s, body) = deploy(port, Some(&op), "%3Aping", SRC_V1);
                assert_eq!(s, 201, "[{tag}] POST /act/modules: {body}");
                let (s, body) = put_code(port, Some(&op), ":ping", SRC_V2);
                assert!(ok(s), "[{tag}] PUT code: {s} {body}");
                let (s, body) = code_of(port, ":ping");
                assert!(s == 200 && body.contains("second-version"), "[{tag}] {s} {body}");
            });
        }
    }
}

fn a_path_scoped_sub_token_is_never_the_operator() {
    if !have_runner() {
        return;
    }
    let op = bearer(OPERATOR);
    for (b, iso) in backends() {
        with_host(true, Some("implicit"), iso, |port| {
            let (s, body) = http(port, "PUT", "/act/ws/1", Some(&op), "application/json", r#"{"a":"1"}"#);
            assert!(ok(s), "[{b}] seed: {s} {body}");
            let (s, body) =
                http(port, "POST", "/act/tokens/sub", Some(&op), "application/json", r#"{"prefix":"ws/1"}"#);
            assert_eq!(s, 200, "[{b}] the operator mints a sub-token (control): {body}");
            let v: serde_json::Value = serde_json::from_str(&body).expect("mint JSON");
            let tok = v["token"].as_str().unwrap_or_else(|| panic!("token member in {body}")).to_string();

            let (s, body) = deploy(port, Some(&tok), "%3Aping", SRC_V1);
            assert!(s == 401 || s == 403, "[{b}] sub-token POST: {s} {body}");
            let (s, body) = put_code(port, Some(&tok), ":ping", SRC_V1);
            assert!(s == 401 || s == 403, "[{b}] sub-token PUT code: {s} {body}");
            let (s, body) = rollback(port, Some(&tok), ":ping", &bogus_target());
            assert!(s == 401 || s == 403, "[{b}] sub-token rollback: {s} {body}");
            assert_absent(b, port, ":ping", "after sub-token attempts");
        });
    }
}

fn an_open_host_still_accepts_an_anonymous_root_deploy() {
    if !have_runner() {
        return;
    }
    for (b, iso) in backends() {
        with_host(false, None, iso, |port| {
            let (s, body) = deploy(port, None, "%3Aping", SRC_V1);
            assert_eq!(s, 201, "[{b}] no auth configured: root deploy stays open: {body}");
            let (s, body) = put_code(port, None, ":ping", SRC_V2);
            assert!(ok(s), "[{b}] open-host PUT code: {s} {body}");
            let (s, body) = http(port, "GET", "/act/:ping/code", None, "application/json", "");
            assert!(s == 200 && body.contains("second-version"), "[{b}] {s} {body}");
        });
    }
}

fn a_verb_on_an_object_the_caller_owns_is_unaffected() {
    if !have_runner() {
        return;
    }
    let alice = bearer("alice");
    for (b, iso) in backends() {
        for mode in MODES {
            let tag = format!("{b}/{mode}");
            with_host(true, Some(mode), iso, |port| {
                let (s, body) = http(port, "PUT", "/act/thing", Some(&alice), "application/json", r#"{"k":"v"}"#);
                assert!(ok(s), "[{tag}] alice creates her object: {s} {body}");
                let (s, body) = deploy(port, Some(&alice), "thing:ping", SRC_V1);
                assert_eq!(s, 201, "[{tag}] alice deploys a verb on her own object: {body}");
                let (s, body) = put_code(port, Some(&alice), "thing:ping", SRC_V2);
                assert!(ok(s), "[{tag}] alice replaces it: {s} {body}");
            });
        }
    }
}

fn a_leading_wildcard_root_deploy_is_refused_to_a_non_operator() {
    if !have_runner() {
        return;
    }
    let alice = bearer("alice");
    let op = bearer(OPERATOR);
    for (b, iso) in backends() {
        for mode in MODES {
            let tag = format!("{b}/{mode}");
            with_host(true, Some(mode), iso, |port| {
                let (s, body) = deploy(port, Some(&alice), "%7Bid%7D%3Aping", SRC_V1);
                if mode == "implicit" {
                    assert_eq!(s, 403, "[{tag}] wildcard root deploy by a non-operator: {s} {body}");
                } else {
                    // `strict` refuses a wildcard-rooted verb outright today (409);
                    // that stricter answer is kept, and 403 is equally acceptable.
                    assert!(s == 403 || s == 409, "[{tag}] wildcard root deploy by a non-operator: {s} {body}");
                }
                assert_absent(&tag, port, "%7Bid%7D:ping", "after the wildcard deploy");
                let (s, body) = put_code(port, Some(&alice), "%7Bid%7D:ping", SRC_V1);
                assert!(s == 403 || s == 409, "[{tag}] wildcard PUT code by a non-operator: {s} {body}");
                assert_absent(&tag, port, "%7Bid%7D:ping", "after the wildcard PUT");

                if mode == "implicit" {
                    let (s, body) = deploy(port, Some(&op), "%7Bid%7D%3Aping", SRC_V1);
                    assert_eq!(s, 201, "[{tag}] control: the operator may deploy a wildcard root verb: {body}");
                }
            });
        }
    }
}

fn the_refusal_is_fixed_text_that_names_the_rule_and_not_the_caller() {
    if !have_runner() {
        return;
    }
    for (b, iso) in backends() {
        with_host(true, Some("implicit"), iso, |port| {
            let mut details = Vec::new();
            for sub in ["alice", "bob\"<i>zz"] {
                let tok = bearer(sub);
                let (s, body) = deploy(port, Some(&tok), "%3Aping", SRC_V1);
                assert_eq!(s, 403, "[{b}] {sub}: {body}");
                details.push(detail_of(b, "POST", &body));
                let (s, body) = put_code(port, Some(&tok), ":ping", SRC_V1);
                assert_eq!(s, 403, "[{b}] {sub}: {body}");
                details.push(detail_of(b, "PUT", &body));
                let (s, body) = rollback(port, Some(&tok), ":ping", &bogus_target());
                assert_eq!(s, 403, "[{b}] {sub}: {body}");
                details.push(detail_of(b, "rollback", &body));
            }
            // Same text for every caller and every route: nothing about the caller leaks.
            assert!(details.iter().all(|d| d == &details[0]), "[{b}] detail must be fixed text: {details:?}");
            let d = &details[0];
            assert!(d.to_lowercase().contains("operator"), "[{b}] the detail names the rule: {d}");
            for leak in ["alice", "bob", OPERATOR, "ping"] {
                assert!(!d.contains(leak), "[{b}] the detail must not echo `{leak}`: {d}");
            }
        });
    }
}

#[test]
fn root_deploy_operator_only_boot_batch_01() {
    batch!(
        a_non_operator_root_deploy_is_refused_on_all_three_routes_in_every_binding_mode,
        a_non_operator_cannot_replace_or_roll_back_an_operator_root_verb,
        the_operator_can_deploy_a_root_verb_by_every_route,
        a_path_scoped_sub_token_is_never_the_operator,
    );
}

#[test]
fn root_deploy_operator_only_boot_batch_02() {
    batch!(
        an_open_host_still_accepts_an_anonymous_root_deploy,
        a_verb_on_an_object_the_caller_owns_is_unaffected,
        a_leading_wildcard_root_deploy_is_refused_to_a_non_operator,
        the_refusal_is_fixed_text_that_names_the_rule_and_not_the_caller,
    );
}
