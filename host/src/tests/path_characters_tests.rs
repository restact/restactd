//! ADR-0234: a new path holds no control, format or blank character, and no segment starts or ends with a
//! space. Creation only: an object or verb already stored at such a path stays usable.
//!
//! Every case loops [`backends`] (Mem, Fs and, under `--features postgres` with `RESTACT_DATABASE_URL`,
//! PostgreSQL). Cells named `control` pin what the rule must leave as it is.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

use crate::policy::ObjectBinding;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::anchored_definitions_tests::{raw, raw_send, R};
use crate::tests::grants_tests::{backends, token, Backend};
use crate::tests::path_depth_tests::{
    bound_ops, foreign_ops, have_probe, have_remove_probe, held_write_then_delete, isolated,
    isolated_write_then_delete, name, report, rig_on, rig_with, scratch, spec, Rig, Verb, JSON,
};
use crate::tests::running_read_rules_moment_tests::{at_gate, start};
use crate::tests::running_read_rules_policy_tests::{declared, stored, Kept, World, ANCHOR};
use crate::tests::running_read_rules_tests::{MEMBER, NONE, VALUE};
use crate::wasm_exec::{NativeCtx, NativeHandler};

const OBJECT_TEXT: &str =
    "a new object's path may hold no control, format or blank character, and no segment may start or end with a space";
const ROUTE_TEXT: &str =
    "a verb's object path may hold no control, format or blank character, and no segment may start or end with a space";
const COMMIT_TEXT: &str =
    "a write this call held would create an object whose path is too deep, holds a hidden character or has a \
                           segment that starts or ends with a space; none of the writes it still held were stored";
const DEPTH_TEXT: &str = "a new object's path may have at most 32 segments";
const HIDING: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
/// Characters that no verb script line splits on.
const ZWSP: &str = "\u{200b}";

/// Percent-encode everything a URL path or a query value could not hold as it is.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'-' | b'.' | b'_' | b'~' | b'/' | b':' => (b as char).to_string(),
            b if b.is_ascii_alphanumeric() => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn short(s: &str) -> String {
    s.chars().take(200).collect()
}

fn refusal(r: &R) -> Result<(), String> {
    let (code, detail) = (&r.json["restact_code"], &r.json["detail"]);
    if r.status == StatusCode::BAD_REQUEST && code == "invalid-input" && detail == OBJECT_TEXT {
        return Ok(());
    }
    Err(format!("wanted 400 invalid-input with the object text, got {} {}", r.status, short(&r.text)))
}

fn line_refusal(line: &str) -> Result<(), String> {
    if line == format!("ERR:invalid-input:{OBJECT_TEXT}") {
        return Ok(());
    }
    Err(format!("wanted ERR:invalid-input with the object text, got '{}'", short(line)))
}

// ---- the predicate ---------------------------------------------------------------------------------

/// The counts for Unicode 17.0: Cc, Cf, Zl, Zp, Zs but U+0020, Default_Ignorable_Code_Point and U+2800.
#[test]
fn the_predicate_refuses_exactly_these_code_points() {
    let refused = |before: char| {
        (0..=u32::from(char::MAX))
            .filter_map(char::from_u32)
            .filter(|c| crate::wasm_exec::hidden_path_char(&format!("{before}{c}b")))
            .count()
    };
    // After U+0645 the two joiners and the 260 variation selectors pass.
    assert_eq!((refused('a'), refused('\u{645}')), (4290, 4028));
}

/// (path, refused, why).
const EXAMPLES: &[(&str, bool, &str)] = &[
    ("\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{645}", false, "control: a Persian word with U+200C"),
    ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", false, "control: family emoji"),
    ("\u{1f469}\u{1f3fd}\u{200d}\u{1f680}", false, "control: astronaut emoji"),
    ("\u{2764}\u{fe0f}\u{200d}\u{1f525}", false, "control: heart on fire"),
    ("1\u{fe0f}\u{20e3}", false, "control: keycap 1"),
    ("\u{1f1e9}\u{1f1ea}", false, "control: flag of Germany"),
    ("a b", false, "control: an inner space"),
    ("admin\u{200d}", true, "a joiner after ASCII"),
    ("\u{200c}admin", true, "U+200C at the start of a segment"),
    ("\u{645}\u{200c}\u{200c}\u{645}", true, "two joiners in a row"),
    ("PDF\u{200c}\u{647}\u{627}", true, "U+200C between Latin and a Persian suffix"),
    ("\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}", true, "flag of England (tags)"),
    ("\u{6771}\u{4eac}\u{3000}\u{90fd}", true, "full-width space"),
    ("a b ", true, "space at the end"),
    (" a", true, "space at the start"),
    ("a\u{200b}b", true, "zero width space"),
    ("a\nb", true, "line break"),
    ("a\u{a0}b", true, "no-break space"),
    ("a\u{202e}b", true, "right-to-left override"),
    ("a\u{3164}b", true, "Hangul filler"),
    ("a\u{2800}b", true, "blank braille"),
    ("a\u{2028}b", true, "line separator"),
];

#[test]
fn the_examples_are_judged_in_either_segment() {
    let mut failures = Vec::new();
    for (path, refused, why) in EXAMPLES {
        for p in [path.to_string(), format!("x/{path}"), format!("{path}/x")] {
            if crate::wasm_exec::hidden_path_char(&p) != *refused {
                failures.push(format!("{why}: {p:?} wanted refused={refused}"));
            }
        }
    }
    report(failures);
}

// ---- rigs ------------------------------------------------------------------------------------------

/// A rig with the object-binding mode and the `/mcp` endpoint set, and verbs `nat` (and `run`, the guest
/// probe) at `<home>/{id}`.
async fn verbs_rig(b: &Backend, binding: ObjectBinding, atomic: bool, home: &str, wasm: Option<&[u8]>) -> Rig {
    let mut r = rig_with(b.store.clone(), atomic, None, |e| e.set_object_binding(binding));
    let st = Arc::get_mut(&mut r.st).expect("state not shared yet");
    st.object_binding = binding;
    st.mcp_enabled = true;
    // Strict binding needs the anchor object to exist before a verb is deployed on it.
    r.seed(home, &[]);
    let pattern = format!("{home}/{{id}}");
    Verb::Native.deploy_as(&r, &pattern, "nat", spec(&r.owner)).await;
    if let Some(w) = wasm {
        Verb::Guest(w).deploy(&r, &pattern).await;
    }
    r
}

/// Count every `onCreate`/`onChange` under `<root>/{id}`.
fn hooks(r: &Rig, root: &str) -> Arc<AtomicUsize> {
    let fired = Arc::new(AtomicUsize::new(0));
    for hook in ["onCreate", "onChange"] {
        let n = fired.clone();
        let count: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
            n.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        });
        r.exec.register_native_verb(&format!("{root}/{{id}}:{hook}"), spec(&r.owner), count);
    }
    fired
}

/// `/mcp` `call_action` of `route`, answering the tool's text.
async fn mcp_call(r: &Rig, route: &str, input: &str) -> String {
    let params = json!({"name": "call_action", "arguments": {"route": route, "input": input}});
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
    let req = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "localhost")
        .header("authorization", format!("Bearer {}", token(&r.owner)))
        .header("content-type", JSON)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .body(axum::body::Body::from(call.to_string()))
        .expect("request");
    let got = raw_send(&r.st, req).await;
    match got.json["result"]["content"][0]["text"].as_str() {
        Some(t) => t.to_string(),
        None => got.text,
    }
}

async fn post_ops(r: &Rig, route: &str, ops: &str) -> R {
    r.http("POST", &enc(route), "text/plain", &format!("multi\n{ops}")).await
}

// ---- every creating interface ----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn every_creating_interface_refuses_a_hidden_new_path() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        for binding in [ObjectBinding::Implicit, ObjectBinding::Strict] {
            for atomic in [false, true] {
                let cell = format!("[{} {binding:?} atomic={atomic}]", b.name);
                let (home, root) = (name("hm"), name("nw"));
                let (_home, _root) = (scratch(&b, &home), scratch(&b, &root));
                let r = verbs_rig(&b, binding, atomic, &home, wasm.as_deref()).await;
                let (under_root, under_home) = (hooks(&r, &root), hooks(&r, &home));
                let count = || r.st.store.owner_object_count(&r.owner).expect("count");
                let before = count();
                let mut next = 0;
                let mut fresh = |under: &str| {
                    next += 1;
                    format!("{under}/a{ZWSP}{next}")
                };
                let check = |what: &str, path: &str, answer: Result<(), String>, out: &mut Vec<String>| {
                    if let Err(e) = answer {
                        out.push(format!("{cell} {what}: {e}"));
                    }
                    if !r.stored(path).is_empty() {
                        out.push(format!("{cell} {what}: the object was stored"));
                    }
                    let events = r.exec.event_bus().subscribe(path, 0).0.len();
                    if events != 0 {
                        out.push(format!("{cell} {what}: {events} events"));
                    }
                };

                for (what, ctype, body) in [("PUT", JSON, r#"{"k":"v"}"#), ("binary PUT", "text/plain", "x")] {
                    let path = fresh(&root);
                    let got = r.http("PUT", &enc(&path), ctype, body).await;
                    check(what, &path, refusal(&got), &mut failures);
                }
                let mut verbs = vec![(Verb::Native, "nat")];
                if let Some(w) = wasm.as_deref() {
                    verbs.push((Verb::Guest(w), "run"));
                }
                for (verb, label) in verbs {
                    for op in foreign_ops(verb) {
                        // A compare-and-swap is not admitted under atomic invocation.
                        if atomic && op.starts_with("cas") {
                            continue;
                        }
                        let path = fresh(&root);
                        let got = post_ops(&r, &format!("{home}/x:{label}"), &op.replace("{p}", &path)).await;
                        check(&format!("{label} {op}"), &path, line_refusal(&got.text), &mut failures);
                    }
                    for op in bound_ops(verb) {
                        let path = fresh(&home);
                        let got = post_ops(&r, &format!("{path}:{label}"), op).await;
                        check(&format!("{label} bound {op}"), &path, line_refusal(&got.text), &mut failures);
                    }
                }
                let path = fresh(&root);
                let text = mcp_call(&r, &format!("{home}/x:nat"), &format!("setat {path} k v")).await;
                check("/mcp call_action", &path, line_refusal(&text), &mut failures);

                let (used, fired) =
                    (count() - before, under_root.load(Ordering::SeqCst) + under_home.load(Ordering::SeqCst));
                if used != 0 || fired != 0 {
                    failures.push(format!("{cell}: {used} objects charged, {fired} hooks fired"));
                }
                // Control: the same rig does create, charge and fire at a plain path.
                let plain = format!("{root}/plain");
                let got = post_ops(&r, &format!("{home}/x:nat"), &format!("setat {plain} k v")).await;
                assert_eq!(got.text, "ok", "{cell} control");
                assert!(!r.stored(&plain).is_empty() && count() > before, "{cell} control: stored and charged");
                assert!(
                    under_root.load(Ordering::SeqCst) + under_home.load(Ordering::SeqCst) > fired,
                    "{cell} control: hook"
                );
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_isolation_worker_refuses_a_hidden_new_path() {
    let Some(wasm) = have_probe() else { return };
    let iso = isolated();
    let home = name("hm");
    iso.deploy(&wasm, &format!("{home}/{{id}}:run"), "").await;
    let root = name("is");
    let mut failures = Vec::new();
    for (path, bound, op) in [(format!("{root}/a{ZWSP}b"), false, "setat"), (format!("{home}/c{ZWSP}d"), true, "set")] {
        let (route, line) = if bound {
            (format!("{path}:run"), format!("{op} k v"))
        } else {
            (format!("{home}/x:run"), format!("{op} {path} k v"))
        };
        let got = raw(
            &iso.st,
            "POST",
            &format!("/act/{}", enc(&route)),
            Some(&iso.token),
            Some("text/plain"),
            &format!("multi\n{line}"),
        )
        .await;
        if let Err(e) = line_refusal(&got.text) {
            failures.push(format!("{op}: {e}"));
        }
        if !iso.store.get_attrs(&path).expect("get_attrs").is_empty() {
            failures.push(format!("{op}: the object was stored"));
        }
    }
    let path = format!("{root}/e{ZWSP}f");
    let got = raw(&iso.st, "PUT", &format!("/act/{}", enc(&path)), Some(&iso.token), Some(JSON), r#"{"k":"v"}"#).await;
    if let Err(e) = refusal(&got) {
        failures.push(format!("PUT: {e}"));
    }
    let plain = format!("{root}/plain");
    let got = raw(
        &iso.st,
        "POST",
        &format!("/act/{home}/x:run"),
        Some(&iso.token),
        Some("text/plain"),
        &format!("multi\nsetat {plain} k v"),
    )
    .await;
    assert_eq!(got.text, "ok", "control: the worker creates at a plain path");
    report(failures);
}

// ---- already stored --------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_object_at_a_hidden_path_stays_usable_and_cannot_be_created_again() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (label, tail) in [("zwsp", "a\u{200b}b"), ("line break", "a\nb"), ("edge space", "a ")] {
                let cell = format!("[{} atomic={atomic} {label}]", b.name);
                let (home, root) = (name("hm"), name("st"));
                let (_home, _root) = (scratch(&b, &home), scratch(&b, &root));
                let r = verbs_rig(&b, ObjectBinding::Implicit, atomic, &home, wasm.as_deref()).await;
                let path = format!("{root}/{tail}");
                r.seed(&path, &[]);
                let uri = enc(&path);

                for method in ["GET", "HEAD"] {
                    let got = r.http(method, &uri, JSON, "").await;
                    assert_eq!(got.status, StatusCode::OK, "{cell} control {method}: {}", got.text);
                }
                let list = raw(&r.st, "GET", &format!("/act?prefix={root}/"), Some(&token(&r.owner)), None, "").await;
                let listed = serde_json::to_string(&path).expect("json");
                assert!(list.text.contains(&listed), "{cell} control listing: {}", list.text);
                for (ctype, body) in [(JSON, r#"{"k":"2"}"#), ("text/plain", "bytes")] {
                    let got = r.http("PUT", &uri, ctype, body).await;
                    assert!(got.status.is_success(), "{cell} control PUT {ctype}: {} {}", got.status, got.text);
                }
                // A script line splits on white space, so only the first spelling reaches a verb.
                if label == "zwsp" {
                    r.seed(&path, &[]);
                    let got = post_ops(&r, &format!("{home}/x:nat"), &format!("setat {path} k v")).await;
                    assert_eq!(got.text, "ok", "{cell} control native set-at");
                    if wasm.is_some() {
                        let got = post_ops(&r, &format!("{home}/x:run"), &format!("setat {path} k w")).await;
                        assert_eq!(got.text, "ok", "{cell} control guest set-at");
                    }
                }
                let got = r.http("DELETE", &uri, JSON, "").await;
                assert_eq!(got.status, StatusCode::NO_CONTENT, "{cell} control DELETE: {}", got.text);

                let got = r.http("PUT", &uri, JSON, r#"{"k":"v"}"#).await;
                if let Err(e) = refusal(&got) {
                    failures.push(format!("{cell} PUT after DELETE: {e}"));
                }
                if !r.stored(&path).is_empty() {
                    failures.push(format!("{cell}: created again"));
                }
            }
        }
    }
    report(failures);
}

// ---- no oracle -------------------------------------------------------------------------------------

/// Status, header fields and body of one request, `path` written `{p}`.
type Seen = (StatusCode, Vec<(String, String)>, String);

#[derive(Clone, Copy)]
struct Op {
    what: &'static str,
    method: &'static str,
    header: Option<(&'static str, &'static str)>,
    ctype: &'static str,
    body: &'static str,
    /// A verb on another object runs this line, `{p}` the target.
    verb: Option<(&'static str, &'static str)>,
    creates: bool,
}

const fn http(what: &'static str, method: &'static str, ctype: &'static str, body: &'static str, creates: bool) -> Op {
    Op { what, method, header: None, ctype, body, verb: None, creates }
}

fn ops(guest: bool) -> Vec<Op> {
    let put = http("PUT", "PUT", JSON, r#"{"k":"w"}"#, true);
    let mut v = vec![
        put,
        http("binary PUT", "PUT", "text/plain", "w", true),
        Op { what: "PUT if-match", header: Some(("if-match", "\"x\"")), ..put },
        Op { what: "PUT if-none-match", header: Some(("if-none-match", "*")), ..put },
        Op { what: "set-at", verb: Some(("nat", "setat {p} k w")), ..put },
        http("DELETE", "DELETE", "", "", false),
        http("GET", "GET", "", "", false),
    ];
    if guest {
        v.push(Op { what: "set-at-if", verb: Some(("run", "cas {p} k \"w\" -")), ..put });
    }
    v
}

async fn seen(r: &Rig, op: Op, home: &str, path: &str, who: Option<&str>) -> Seen {
    let (method, uri, ctype, body) = match op.verb {
        Some((verb, line)) => {
            let body = format!("multi\n{}", line.replace("{p}", path));
            ("POST", format!("/act/{home}/x:{verb}"), "text/plain", body)
        }
        None => (op.method, format!("/act/{}", enc(path)), op.ctype, op.body.to_string()),
    };
    let mut req = axum::http::Request::builder().method(method).uri(uri);
    if let Some(t) = who {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    if !ctype.is_empty() {
        req = req.header("content-type", ctype);
    }
    if let Some((k, v)) = op.header {
        req = req.header(k, v);
    }
    let req = req.body(axum::body::Body::from(body)).expect("request");
    let resp = crate::grants::test_router(&r.st).oneshot(req).await.expect("response");
    let status = resp.status();
    let scrub = |s: &str| s.replace(path, "{p}").replace(&enc(path), "{p}");
    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| k.as_str() != "date")
        .map(|(k, v)| (k.to_string(), scrub(&String::from_utf8_lossy(v.as_bytes()))))
        .collect();
    headers.sort();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, headers, scrub(&String::from_utf8_lossy(&bytes)))
}

/// Whether the answer is the path refusal, as HTTP or as a verb's line.
fn is_refused(s: &Seen) -> bool {
    s.2.contains(OBJECT_TEXT) && s.2.contains("invalid-input")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_stored_path_answers_a_caller_without_rights_as_a_free_one() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for b in backends() {
        let (home, root) = (name("hm"), name("or"));
        let (_home, _root) = (scratch(&b, &home), scratch(&b, &root));
        let r = verbs_rig(&b, ObjectBinding::Implicit, false, &home, wasm.as_deref()).await;
        let stranger = token(&name("bob"));
        let mut next = 0;
        for (who, tok) in [("stranger", Some(stranger.as_str())), ("anonymous", None)] {
            for op in ops(wasm.is_some()) {
                next += 1;
                let (free, held) = (format!("{root}/free{ZWSP}{next}"), format!("{root}/held{ZWSP}{next}"));
                r.seed(&held, &[("$policy", HIDING)]);
                let before = r.stored(&held);
                let a = seen(&r, op, &home, &free, tok).await;
                let c = seen(&r, op, &home, &held, tok).await;
                let cell = format!("[{}] {who} {}", b.name, op.what);
                if a != c {
                    failures.push(format!("{cell}: free {} {} / held {} {}", a.0, short(&a.2), c.0, short(&c.2)));
                }
                // The data plane answers an anonymous write 401 before it reads the path.
                if op.creates && (tok.is_some() || op.verb.is_some()) && !is_refused(&a) {
                    failures.push(format!("{cell}, free: wanted the refusal, got {} {}", a.0, short(&a.2)));
                }
                assert_eq!(r.stored(&held), before, "{cell}: the stored object changed");
            }
        }
        // May write and not read: the stored object works as before, and a free path is refused.
        let writer = name("carol");
        let writer_token = token(&writer);
        let policy = format!(r#"{{"read":["owner"],"write":["owner","sub:{writer}"],"delete":["owner"]}}"#);
        let owner_token = token(&r.owner);
        for (who, tok, extra) in
            [("writer", writer_token.as_str(), Some(policy.as_str())), ("owner", owner_token.as_str(), None)]
        {
            for op in ops(wasm.is_some()).into_iter().filter(|o| o.creates && o.header.is_none()) {
                next += 1;
                let (free, held) = (format!("{root}/free{ZWSP}{next}"), format!("{root}/held{ZWSP}{next}"));
                r.seed(&held, extra.map(|p| [("$policy", p)]).as_ref().map_or(&[], |e| e.as_slice()));
                let a = seen(&r, op, &home, &free, Some(tok)).await;
                let c = seen(&r, op, &home, &held, Some(tok)).await;
                let cell = format!("[{}] {who} {}", b.name, op.what);
                if !is_refused(&a) {
                    failures.push(format!("{cell}, free: wanted the refusal, got {} {}", a.0, short(&a.2)));
                }
                // `set-at-if` may miss its expectation on the stored object; only this refusal is ruled out.
                if is_refused(&c) || !c.0.is_success() {
                    failures.push(format!("{cell}, control stored: {} {}", c.0, short(&c.2)));
                }
            }
        }
    }
    report(failures);
}

/// Control: a read or a delete creates nothing, so a free hidden path answers as a free plain one.
#[tokio::test(flavor = "multi_thread")]
async fn control_a_read_or_delete_of_a_free_hidden_path_is_as_of_a_plain_one() {
    for b in backends() {
        let (home, root) = (name("hm"), name("rd"));
        let (_home, _root) = (scratch(&b, &home), scratch(&b, &root));
        let r = verbs_rig(&b, ObjectBinding::Implicit, false, &home, None).await;
        let (owner, stranger) = (token(&r.owner), token(&name("bob")));
        for who in [None, Some(owner.as_str()), Some(stranger.as_str())] {
            for op in [http("GET", "GET", "", "", false), http("DELETE", "DELETE", "", "", false)] {
                let a = seen(&r, op, &home, &format!("{root}/a{ZWSP}b"), who).await;
                let c = seen(&r, op, &home, &format!("{root}/plain"), who).await;
                assert_eq!(a, c, "[{}] {} anonymous={}", b.name, op.what, who.is_none());
                if who.is_some() {
                    assert_eq!(a.0, StatusCode::NOT_FOUND, "[{}] {}", b.name, op.what);
                }
            }
        }
    }
}

// ---- both limits -----------------------------------------------------------------------------------

/// The segment limit answers first, at every place.
#[tokio::test(flavor = "multi_thread")]
async fn control_a_path_too_deep_and_hidden_is_answered_with_the_segment_limit() {
    let mut failures = Vec::new();
    for b in backends() {
        let (home, root) = (name("hm"), name("bt"));
        let (_home, _root) = (scratch(&b, &home), scratch(&b, &root));
        let r = verbs_rig(&b, ObjectBinding::Implicit, false, &home, None).await;
        let stem = format!("{root}/a{ZWSP}{}", "/s".repeat(30));
        let path = format!("{stem}/x");
        assert_eq!(path.split('/').count(), 33);
        let stranger = token(&name("bob"));
        r.seed(&format!("{stem}/held"), &[("$policy", HIDING)]);
        let mut answers = Vec::new();
        for (what, who, target, ctype, body) in [
            ("PUT", &token(&r.owner), &path, JSON, r#"{"k":"v"}"#),
            ("binary PUT", &token(&r.owner), &path, "text/plain", "x"),
            ("stranger PUT on a stored one", &stranger, &format!("{stem}/held"), JSON, r#"{"k":"v"}"#),
        ] {
            let got = raw(&r.st, "PUT", &format!("/act/{}", enc(target)), Some(who), Some(ctype), body).await;
            answers.push((what, got.json["detail"].as_str().unwrap_or(&got.text).to_string()));
        }
        let got = post_ops(&r, &format!("{home}/x:nat"), &format!("setat {path} k v")).await;
        answers.push(("set-at", got.text.replace("ERR:invalid-input:", "")));
        Verb::Native.deploy_as(&r, &format!("{stem}/{{id}}"), "nat", spec(&r.owner)).await;
        let got = post_ops(&r, &format!("{path}:nat"), "set k v").await;
        answers.push(("bound set", got.text.replace("ERR:invalid-input:", "")));
        let err = seed_plan(&r, json!({ "object": path, "members": { "k": "v" } })).err().unwrap_or_default();
        answers.push(("seed", if err.contains(DEPTH_TEXT) { DEPTH_TEXT.to_string() } else { err }));
        // The plan refuses it, so an object stored there is not written either.
        let entry = json!({ "object": format!("{stem}/held"), "members": { "k": "v" } });
        let err = seed_plan(&r, entry).err().unwrap_or_default();
        answers.push(("seed on a stored one", if err.contains(DEPTH_TEXT) { DEPTH_TEXT.to_string() } else { err }));
        for (what, detail) in answers {
            if detail != DEPTH_TEXT {
                failures.push(format!("[{}] {what}: {}", b.name, short(&detail)));
            }
        }
    }
    report(failures);
}

// ---- the recheck at a commit -----------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_held_write_does_not_create_a_hidden_object_deleted_since_the_call() {
    let logs = CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    let mut failures = Vec::new();
    for b in backends() {
        for (atomic, foreign) in [(false, false), (true, false), (true, true)] {
            let r = rig_on(b.store.clone(), atomic, None);
            for (hidden, tail) in [(false, "ab".to_string()), (true, format!("a{ZWSP}b"))] {
                let n = format!("[{} atomic={atomic} foreign={foreign}] hidden={hidden}", b.name);
                let (root, home) = (name("dl"), name("hm"));
                let (_scratch, _home) = (scratch(&b, &root), scratch(&b, &home));
                let path = format!("{root}/{tail}");
                r.seed(&path, &[]);
                let got = held_write_then_delete(&r, &logs, &home, &path, foreign).await;
                if !hidden {
                    assert!(got.status == StatusCode::OK && got.created, "{n} control: {} {}", got.status, got.text);
                    assert!(got.events > 0 && got.fired > 0 && got.logged == 0, "{n} control");
                    continue;
                }
                if got.created {
                    failures.push(format!("{n}: the object was created again"));
                }
                if got.events != 0 || got.fired != 0 || got.logged != 1 {
                    failures.push(format!("{n}: {} events, {} hooks, {} log lines", got.events, got.fired, got.logged));
                }
                if got.status != StatusCode::UNPROCESSABLE_ENTITY
                    || !got.text.contains("invalid-input")
                    || !got.text.contains(COMMIT_TEXT)
                {
                    failures.push(format!("{n}: answered {} {}", got.status, got.text));
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_isolation_worker_does_not_create_a_hidden_object_deleted_since_the_call() {
    let Some(wasm) = have_remove_probe() else { return };
    let iso = isolated();
    let (got, stored, names) = isolated_write_then_delete(&iso, &wasm, &format!("{}/ab", name("iso"))).await;
    assert_eq!((got.status, got.text.as_str()), (StatusCode::OK, "ok\nok"), "control: both calls answered");
    assert_eq!(stored.get("k2"), Some(&json!("v")), "control: the write creates the object again");
    assert_eq!(names, ["onDelete", "onCreate"], "control");
    let (got, stored, names) = isolated_write_then_delete(&iso, &wasm, &format!("{}/a{ZWSP}b", name("iso"))).await;
    assert_eq!(got.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", got.text);
    assert!(got.text.contains("invalid-input"), "{}", got.text);
    assert!(stored.is_empty(), "the object was created again: {stored:?}");
    assert_eq!(names, ["onDelete"]);
}

// ---- routes ----------------------------------------------------------------------------------------

async fn send_code(r: &Rig, method: &str, uri: &str, tok: &str, code: &[u8]) -> R {
    let req = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {tok}"))
        .header("content-type", "application/wasm")
        .body(axum::body::Body::from(code.to_vec()))
        .expect("request");
    raw_send(&r.st, req).await
}

fn route_refusal(r: &R) -> Result<(), String> {
    if r.status == StatusCode::BAD_REQUEST
        && r.json["restact_code"] == "invalid-input"
        && r.json["detail"] == ROUTE_TEXT
        && r.text.contains(r#""parameter":"verb""#)
    {
        return Ok(());
    }
    Err(format!("wanted 400 invalid-input, parameter verb, with the route text, got {} {}", r.status, short(&r.text)))
}

fn verb_opts(owner: &str) -> crate::wasm_exec::DeployOptions {
    let mut opts = crate::tests::wasi_wall_tests::wait_opts();
    opts.limits.wall_clock_ms = 30_000;
    opts.policy = crate::policy::Policy::default_for(owner);
    opts.grant_data = true;
    opts
}

fn record(b: &Backend, route: &str) -> Option<crate::store::DeploymentRecord> {
    b.store.deployment(&crate::registry::canonical_route(route)).expect("deployment")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hidden_route_takes_no_new_code() {
    let (Some(wasm), Some(other)) = (have_probe(), have_remove_probe()) else { return };
    let mut failures = Vec::new();
    for b in backends() {
        for (label, segment) in
            [("zwsp", "d\u{200b}"), ("no-break space", "d\u{a0}e"), ("line break", "d\ne"), ("edge space", "d ")]
        {
            let cell = format!("[{} {label}]", b.name);
            let r = rig_on(b.store.clone(), false, None);
            let root = name("rt");
            let _scratch = scratch(&b, &root);
            let (owner, stranger) = (token(&r.owner), token(&name("bob")));
            let route = |under: &str| format!("{root}{under}/{segment}/{{id}}:run");
            let (free, held) = (route("/free"), route("/held"));
            // Past the deploy checks, as a record stored before the rule.
            r.exec.deploy(&held, &other, verb_opts(&r.owner)).expect("store an earlier version");
            let earlier = record(&b, &held).expect("stored").sha256;
            r.exec.deploy(&held, &wasm, verb_opts(&r.owner)).expect("store the verb");
            let before = record(&b, &held).expect("stored");

            for (who, tok) in [("owner", &owner), ("stranger", &stranger)] {
                let mut answers = Vec::new();
                for at in [&free, &held] {
                    let post =
                        send_code(&r, "POST", &format!("/act/modules?verb={}&kind=action", enc(at)), tok, &wasm).await;
                    let put = send_code(&r, "PUT", &format!("/act/{}/code", enc(at)), tok, &wasm).await;
                    for (how, got) in [("POST", &post), ("PUT code", &put)] {
                        if let Err(e) = route_refusal(got) {
                            failures.push(format!("{cell} {who} {how}: {e}"));
                        }
                    }
                    answers.push([post, put].map(|g| (g.status, g.text.replace("free", "held"))));
                    // Clear what was stored, so the next caller meets a free route.
                    if at == &free && (record(&b, &free).is_some() || r.exec.verb_info(&free).is_some()) {
                        failures.push(format!("{cell} {who}: a verb was stored at the free route"));
                        let _ = r.exec.remove(&free);
                    }
                }
                if answers[0] != answers[1] {
                    failures.push(format!("{cell} {who}: a stored route answers unlike a free one"));
                }
            }
            if record(&b, &held).map(|d| d.sha256) != Some(before.sha256.clone()) {
                failures.push(format!("{cell}: the stored verb's record changed"));
                continue;
            }

            // Control: the stored verb loads, runs, is narrowed, redeclared, rolled back and removed.
            let again = rig_on(b.store.clone(), false, None);
            assert!(again.exec.verb_info(&held).is_some(), "{cell} control: loads");
            let target = held.replace("{id}", "x");
            let got =
                raw(&r.st, "POST", &format!("/act/{}", enc(&target)), Some(&owner), Some("text/plain"), "get k").await;
            assert_eq!(got.status, StatusCode::OK, "{cell} control run: {}", got.text);
            let policy = r#"{"read":"owner","execute":"owner","write":"owner"}"#;
            let got = raw(&r.st, "PUT", &format!("/act/{}/policy", enc(&held)), Some(&owner), Some(JSON), policy).await;
            assert!(got.status.is_success(), "{cell} control policy: {} {}", got.status, got.text);
            let props = r#"{"dataProperties":[]}"#;
            let got = raw(&r.st, "PUT", &format!("/act/{}/props", enc(&held)), Some(&owner), Some(JSON), props).await;
            assert!(got.status.is_success(), "{cell} control props: {} {}", got.status, got.text);
            let to = json!({ "sha256": earlier }).to_string();
            let got = raw(&r.st, "POST", &format!("/act/{}/rollback", enc(&held)), Some(&owner), Some(JSON), &to).await;
            assert!(got.status.is_success(), "{cell} control rollback: {} {}", got.status, got.text);
            assert_eq!(record(&b, &held).map(|d| d.sha256), Some(earlier), "{cell} control rollback");
            let got = raw(&r.st, "DELETE", &format!("/act/{}/code", enc(&held)), Some(&owner), None, "").await;
            assert!(got.status.is_success(), "{cell} control delete: {} {}", got.status, got.text);
        }
    }
    report(failures);
}

/// A rollback plans from the stored record, then writes. A verb removed in between must stay removed on a
/// route that takes no new verb. The removal is forced at the write's own read of the record.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_does_not_recreate_a_removed_verb_on_a_hidden_route() {
    let (Some(wasm), Some(other)) = (have_probe(), have_remove_probe()) else { return };
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None);
        let root = name("rb");
        let _scratch = scratch(&b, &root);
        let route = format!("{root}/d{ZWSP}/{{id}}:run");
        r.exec.deploy(&route, &wasm, verb_opts(&r.owner)).expect("first version");
        r.exec.deploy(&route, &other, verb_opts(&r.owner)).expect("second version");
        let target = record(&b, &route).expect("stored").history.first().expect("history").clone();
        let fired = Arc::new(AtomicUsize::new(0));
        let (exec, gone, n) = (r.exec.clone(), route.clone(), fired.clone());
        r.fault.before_deployment_read(
            &crate::registry::canonical_route(&route),
            1,
            Box::new(move || {
                exec.remove(&gone).expect("registered").expect("removed");
                n.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let got = r.exec.rollback(
            &route,
            &target.sha256,
            target.source_sha256.as_deref(),
            target.source_media_type.as_deref(),
            Some(r.owner.clone()),
            None,
            None,
        );
        assert_eq!(fired.load(Ordering::SeqCst), 1, "[{}] the removal between plan and write did not run", b.name);
        if record(&b, &route).is_some() || r.exec.verb_info(&route).is_some() {
            let answer = match got {
                Some(Ok(_)) => "Ok",
                Some(Err(_)) => "Err",
                None => "None",
            };
            failures.push(format!("[{}] the removed verb was stored again (rollback answered {answer})", b.name));
            let _ = r.exec.remove(&route);
        }
    }
    report(failures);
}

/// A policy write takes the verb from this process's registry, then writes it again. A verb removed in between
/// (by another node) must stay removed on a route that takes no new verb.
#[tokio::test(flavor = "multi_thread")]
async fn a_policy_write_does_not_recreate_a_removed_verb_on_a_hidden_route() {
    let Some(wasm) = have_probe() else { return };
    let runner = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(runner) = std::fs::read(runner) else {
        assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "RESTACT_REQUIRE_JS=1 but no js-runner");
        return;
    };
    let mut failures = Vec::new();
    for b in backends() {
        for script in [false, true] {
            let cell = format!("[{} {}]", b.name, if script { "script" } else { "component" });
            let r = rig_with(b.store.clone(), false, None, |exec| {
                if script {
                    exec.register_script_runtime("text/javascript", &runner).expect("js runner");
                }
            });
            let root = name("pw");
            let _scratch = scratch(&b, &root);
            let route = format!("{root}/d{ZWSP}/{{id}}:run");
            if script {
                let mut opts = verb_opts(&r.owner);
                opts.source_media_type = "text/javascript".to_string();
                r.exec.deploy_source(&route, b"function invoke(i){ return 1; }", opts).expect("store the verb");
            } else {
                r.exec.deploy(&route, &wasm, verb_opts(&r.owner)).expect("store the verb");
            }
            let write =
                || r.exec.set_policy(&route, crate::policy::Policy::default_for(&r.owner), Some(r.owner.clone()), None);
            assert!(matches!(write(), Some(Ok(()))), "{cell} control: a policy write on the stored verb");
            let fired = Arc::new(AtomicUsize::new(0));
            let (exec, gone, n) = (r.exec.clone(), route.clone(), fired.clone());
            r.fault.before_deployment_read(
                &crate::registry::canonical_route(&route),
                0,
                Box::new(move || {
                    exec.remove(&gone).expect("registered").expect("removed");
                    n.fetch_add(1, Ordering::SeqCst);
                }),
            );
            let got = write();
            assert_eq!(fired.load(Ordering::SeqCst), 1, "{cell} the removal between plan and write did not run");
            let refused = matches!(got, Some(Err(_)));
            if !refused || record(&b, &route).is_some() || r.exec.verb_info(&route).is_some() {
                let answer = match got {
                    Some(Ok(())) => "Ok",
                    Some(Err(_)) => "Err",
                    None => "None",
                };
                let stored = record(&b, &route).is_some();
                failures.push(format!("{cell} the policy write answered {answer}, record stored again: {stored}"));
                let _ = r.exec.remove(&route);
            }
        }
    }
    report(failures);
}

// ---- calls -----------------------------------------------------------------------------------------

#[test]
fn a_placeholder_warning_shows_a_valid_name_as_written() {
    let entry = "\u{645}\u{200c}\u{645}/{id}:accept".to_string();
    let warnings = crate::write_rules::placeholder_call_warnings(std::slice::from_ref(&entry));
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains(&entry), "{}", warnings[0].escape_unicode());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_calls_entry_with_a_hidden_character_is_refused_and_shown_escaped() {
    let Some(wasm) = have_probe() else { return };
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None);
        let root = name("cl");
        let _scratch = scratch(&b, &root);
        let owner = token(&r.owner);
        let deploy =
            |verb: &str, calls: String| format!("/act/modules?verb={root}:{verb}&kind=action&calls={}", enc(&calls));
        let persian = format!("{root}/\u{645}\u{200c}\u{645}:run");
        let got = send_code(&r, "POST", &deploy("ok", persian), &owner, &wasm).await;
        assert_eq!(got.status, StatusCode::CREATED, "[{}] control: a joiner in a script: {}", b.name, got.text);

        let got = send_code(&r, "POST", &deploy("bad", format!("{root}/a{ZWSP}b:run")), &owner, &wasm).await;
        let shown = got.json["detail"].as_str().unwrap_or_default().to_lowercase();
        if got.status != StatusCode::BAD_REQUEST
            || got.json["restact_code"] != "invalid-input"
            || !got.text.contains(r#""parameter":"calls""#)
            || got.text.contains(ZWSP)
            || !shown.contains("200b")
        {
            failures.push(format!("[{}] {} {}", b.name, got.status, short(&got.text)));
        }
        if r.exec.verb_info(&format!("{root}:bad")).is_some() {
            failures.push(format!("[{}] the refused verb was stored", b.name));
        }
    }
    report(failures);
}

// ---- seeds -----------------------------------------------------------------------------------------

/// Plan and apply a one-entry seed, answering the refusal.
fn seed_plan(r: &Rig, entry: Value) -> Result<(), String> {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("restact-seed.json"), json!({ "restact_seed": 1, "entries": [entry] }).to_string())
        .expect("manifest");
    std::fs::write(dir.path().join("ok.js"), "function invoke(i){ return 1; }").expect("module");
    let dirs = [std::fs::canonicalize(dir.path()).expect("canonical")];
    let rules = crate::write_rules::WriteRules::from_state(&r.st);
    let plan = crate::seed::plan(&rules, &dirs).map_err(|e| e.to_string())?;
    // A verb entry is judged by the plan; applying one needs the script tier.
    let wants_object =
        std::fs::read_to_string(dir.path().join("restact-seed.json")).expect("manifest").contains("\"object\":");
    if wants_object {
        crate::seed::apply(&r.st, &plan).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[test]
fn a_seed_with_a_hidden_character_is_refused() {
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None);
        let root = name("sd");
        let _scratch = scratch(&b, &root);
        let object = |tail: &str| json!({ "object": format!("{root}/{tail}"), "members": { "k": "v" } });
        let verb = |tail: &str| json!({ "verb": format!("{root}/{tail}:go"), "module": "ok.js" });

        seed_plan(&r, object("\u{645}\u{200c}\u{645}")).expect("control: a Persian name");
        seed_plan(&r, verb("\u{645}\u{200c}\u{645}")).expect("control: a Persian route");
        seed_plan(&r, verb("ab")).expect("control: a plain route");

        for (what, entry) in [("object", object("a\u{200b}b")), ("route", verb("a\u{200b}b"))] {
            match seed_plan(&r, entry) {
                Err(e) if e.contains("blank character") => {}
                other => failures.push(format!("[{}] {what}: {other:?}", b.name)),
            }
        }
        if !r.stored(&format!("{root}/a{ZWSP}b")).is_empty() {
            failures.push(format!("[{}] the refused object was stored", b.name));
        }
    }
    report(failures);
}

// ---- a read while the call runs --------------------------------------------------------------------

/// A running verb is shown what its caller may read only with a write that the commit would take. The member is a
/// `shared` value whose reader `editor` names, so it stays stored when the object goes, and after that only the
/// call's own write can admit bob. A held write is buffered only under atomic-invocation.
#[tokio::test]
async fn a_read_does_not_count_a_write_that_would_create_a_hidden_object_again() {
    let mut failures = Vec::new();
    for b in backends() {
        for (atomic, held) in [(false, false), (true, false), (true, true)] {
            for (hidden, tail, want) in [(false, "p".to_string(), VALUE), (true, format!("p{ZWSP}"), NONE)] {
                let n = format!("[{} atomic={atomic} held={held}] hidden={hidden}", b.name);
                let w = World::new(b.store.clone(), ANCHOR[0], atomic).await;
                let mut w = declared(w, Kept::Shared, &["prop:editor"]).await;
                let record = stored(&w.fx, &w.o);
                w.o = format!("{}/{tail}", w.folder);
                w.fx.st.store.put_attrs(&w.o, &record).expect("store the object directly");

                // Bound to the object itself, or to another one that holds a write to it.
                let (bound, write, read) = if held {
                    let home = format!("{}/home", w.folder);
                    w.fx.put(&home, json!({"x":"1"})).await;
                    (home, format!("setat {} editor bob", w.o), format!("getat {} {MEMBER}", w.o))
                } else {
                    (w.o.clone(), "set editor bob".to_string(), format!("get {MEMBER}"))
                };
                let input = [write, w.fx.hold(), read];
                let pattern = format!("{}/{{id}}", w.folder);
                let begin = || start(&w.fx, &pattern, &bound, "bob", &input);
                let delete = || async { w.fx.st.store.delete_attrs(&w.o).expect("delete") };
                let (call, ()) = at_gate(&w.fx, &w.fx.gate(), begin, delete).await;
                let (ended, out) = call.end();

                assert!(out.len() == input.len() && out[0] == "ok", "{n}: setup: the write and the read");
                // Without the value in the message.
                if out[2] != want {
                    failures.push(format!("{n}: the read answers wrongly"));
                }
                let after = stored(&w.fx, &w.o);
                if hidden && !after.is_empty() {
                    failures.push(format!("{n}: the commit stored the object"));
                }
                if !hidden && after.get("editor") != Some(&json!("bob")) {
                    failures.push(format!("{n}: control: the write was not taken, ended {ended:?}"));
                }
            }
        }
    }
    report(failures);
}
