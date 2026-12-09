//! The conformance runner judges a server only on draft-normative behaviour. These tests run the
//! real `restact-conformance` binary against a stub server and pin how the runner reports:
//!
//! * restact#362: an empty `verbs[]` is a compliant discovery document (CORE/DISC-03 passes);
//!   the check still fails a document with no `verbs` array or a malformed entry.
//! * restact#241: an unset or unreadable wasm fixture skips the checks that need it (exit is not 2)
//!   and the rest of the suite still runs.
//! * restact#240: the conditional verb-description check (OPT/VERB-DESCRIPTION) passes on a server
//!   that echoes the description verbatim and keeps it across `PUT :code`, skips on a server that
//!   omits the key, and fails on each mangling (mutation-checked).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/stub.rs"]
mod stub;

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use stub::{dummy_fixture, run_conformance, run_conformance_args, run_conformance_raw, serve, Reply, Req};

fn discovery_doc(verbs: Value) -> Value {
    json!({
        "service": {
            "version": "0.1",
            "consistency": "conditional",
            "defaultCapabilities": {},
            "features": []
        },
        "verbs": verbs
    })
}

fn bare_server(doc: Value) -> stub::Stub {
    serve(move |req: &Req| {
        if req.path() == "/.well-known/restact" {
            Reply::json(200, doc.clone())
        } else if req.path().split('/').any(|seg| {
            matches!(stub::percent_decode(seg).split(':').next(), Some(".") | Some(".."))
        }) {
            Reply {
                status: 400,
                content_type: "application/problem+json",
                body: json!({"title": "bad request", "restact_code": "invalid-input"}).to_string(),
                location: None,
                headers: Vec::new(),
            }
        } else if req.path().starts_with("/v1/") && stub::percent_decode(req.path()).contains('\u{FFFD}') {
            // A path that is not UTF-8 once decoded is a client error with a problem body.
            Reply {
                status: 400,
                content_type: "application/problem+json",
                body: json!({"title": "bad request", "restact_code": "invalid-input"}).to_string(),
                location: None,
                headers: Vec::new(),
            }
        } else if req.path() == "/v1/nocolon" {
            Reply::json(400, json!({"title": "bad request"}))
        } else if req.path().starts_with("/v1/") && req.path().contains(':') {
            Reply {
                status: 404,
                content_type: "application/problem+json",
                body: json!({"title": "not found", "restact_code": "not-found", "restact_verb": "x"}).to_string(),
                location: None,
                headers: Vec::new(),
            }
        } else {
            Reply::json(404, json!({"title": "not found"}))
        }
    })
}

/// Every fixture env set to a throwaway file, so an unrelated fixture exit cannot hide the verdict.
fn with_all_fixtures(dir: &std::path::Path) -> Vec<(&'static str, String)> {
    vec![
        ("RESTACT_FIX_DEMO", dummy_fixture(dir, "demo.wasm")),
        ("RESTACT_FIX_WC", dummy_fixture(dir, "wc.wasm")),
        ("RESTACT_FIX_NET", dummy_fixture(dir, "net.wasm")),
        ("RESTACT_CONFORMANCE_NO_SETUP", "1".to_string()),
    ]
}

fn as_env<'a>(v: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    v.iter().map(|(k, s)| (*k, s.as_str())).collect()
}

// ---- restact#362 ----------------------------------------------------------------------------

#[test]
fn disc_03_passes_a_compliant_server_with_no_verbs_deployed() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let rep = run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())));
    assert_eq!(
        rep.tag("CORE/DISC-03"),
        "PASS",
        "an empty verbs[] is allowed by the draft's Discovery minimum: {}",
        rep.dump()
    );
}

#[test]
fn disc_03_still_fails_a_document_without_a_verbs_array() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = discovery_doc(json!([]));
    doc.as_object_mut().unwrap().remove("verbs");
    let srv = bare_server(doc);
    let rep = run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())));
    assert_eq!(rep.tag("CORE/DISC-03"), "FAIL", "verbs[] is required: {}", rep.dump());
}

#[test]
fn disc_03_still_fails_a_malformed_verb_entry() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [json!([{"verb": {"name": "b", "kind": "function"}}]), json!([{"route": "a:b"}]), json!([{"route": "a:b", "verb": {"kind": "function"}}])] {
        let srv = bare_server(discovery_doc(bad.clone()));
        let rep = run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())));
        assert_eq!(rep.tag("CORE/DISC-03"), "FAIL", "an entry without route/verb.name/verb.kind is malformed ({bad}): {}", rep.dump());
    }
}

#[test]
fn disc_03_passes_a_well_formed_entry() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([{"route": "a:b", "verb": {"name": "b", "kind": "function"}}])));
    let rep = run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())));
    assert_eq!(rep.tag("CORE/DISC-03"), "PASS", "{}", rep.dump());
}

// ---- restact#241 ----------------------------------------------------------------------------

/// With the wasm fixtures unavailable, a check that needs the `conf:*` verbs setup would have
/// deployed SKIPs; none FAILs.
fn assert_no_fail(rep: &stub::Report) {
    let failed: Vec<String> = rep.verdicts.iter().filter(|(_, (t, _))| t == "FAIL").map(|(id, _)| id.clone()).collect();
    assert!(failed.is_empty(), "checks that cannot run without the fixtures must SKIP, not FAIL: {failed:?}\n{}", rep.dump());
}

#[test]
fn an_unset_fixture_skips_its_checks_instead_of_exiting_2() {
    let srv = bare_server(discovery_doc(json!([])));
    // No fixture env at all, and setup NOT disabled: a server without the wasm tier.
    let rep = run_conformance(&srv.base, &[]);
    assert_ne!(rep.code, Some(2), "a missing fixture must not abort the run: {}", rep.dump());
    assert_eq!(
        rep.tag("CORE/METH-05"),
        "SKIP",
        "a check that needs the demo fixture reports SKIP: {}",
        rep.dump()
    );
    assert!(
        rep.detail("CORE/METH-05").contains("RESTACT_FIX_DEMO"),
        "the skip names the missing fixture variable: {}",
        rep.dump()
    );
    assert_eq!(rep.tag("CORE/DISC-01"), "PASS", "the rest of the suite still runs: {}", rep.dump());
    assert_no_fail(&rep);
    for id in ["CORE/ADDR-01", "CORE/ADDR-02", "CORE/ADDR-03", "CORE/ADDR-04", "CORE/ADDR-05", "CORE/ERR-01"] {
        assert_eq!(rep.tag(id), "PASS", "{id} needs no fixture and must still run: {}", rep.dump());
    }
}

/// DEMO set, WC unset: setup is skipped, but a check that deploys its own `conf:*` verb from the
/// DEMO fixture still runs (it is not blocked behind the skipped setup).
#[test]
fn a_self_deploying_check_still_runs_when_setup_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(["verb-private-default"]);
    // Accepts every module deploy and every policy write, like a host that stores the verb.
    let srv = serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/v1/modules") => Reply::json(201, json!({})),
        ("PUT", p) if p.ends_with("/policy") => Reply::empty(204),
        _ => Reply::json(404, json!({"title": "not found"})),
    });
    let demo = dummy_fixture(dir.path(), "demo.wasm");
    let rep = run_conformance(
        &srv.base,
        &[("RESTACT_FIX_DEMO", demo.as_str()), ("RESTACT_TOKEN_ALICE", "a"), ("RESTACT_TOKEN_BOB", "b")],
    );
    assert_ne!(rep.tag("AUTHZ/KEEP-ON-REPLACE"), "SKIP", "it deploys conf:keep itself: {}", rep.dump());
    assert_ne!(rep.tag("AUTHZ/BORN-PRIVATE"), "SKIP", "it deploys conf:born itself: {}", rep.dump());
}

#[test]
fn an_unreadable_fixture_path_skips_its_checks_instead_of_exiting_2() {
    let srv = bare_server(discovery_doc(json!([])));
    let missing = "/nonexistent/restact-conformance/demo.wasm";
    let rep = run_conformance(
        &srv.base,
        &[("RESTACT_FIX_DEMO", missing), ("RESTACT_FIX_WC", missing), ("RESTACT_FIX_NET", missing)],
    );
    assert_ne!(rep.code, Some(2), "an unreadable fixture must not abort the run: {}", rep.dump());
    assert_eq!(rep.tag("CORE/METH-05"), "SKIP", "{}", rep.dump());
    assert_eq!(rep.tag("CORE/DISC-01"), "PASS", "{}", rep.dump());
    assert_no_fail(&rep);
}

// ---- restact#240 ----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    /// Echoes the description byte for byte and keeps it across PUT :code.
    Faithful,
    /// Never emits the key (a server that declines descriptions).
    Omits,
    /// HTML-escapes angle brackets.
    EscapesMarkup,
    /// Folds a literal `+` to a space.
    FoldsPlus,
    /// Normalizes the embedded newline away.
    FlattensNewline,
    /// Drops every non-ASCII character.
    DropsMultibyte,
    /// Faithful at deploy, but a code-only PUT drops it.
    LosesItOnCodePut,
}

/// Deployed verbs: route and optional description.
type Verbs = Vec<(String, Option<String>)>;

/// A stub that remembers deployed verbs and reports them (with the description handled per `mode`)
/// in discovery.
fn description_server(mode: Mode) -> stub::Stub {
    let verbs: Arc<Mutex<Verbs>> = Arc::new(Mutex::new(Vec::new()));
    serve(move |req: &Req| {
        let mut verbs = verbs.lock().unwrap();
        match (req.method.as_str(), req.path()) {
            ("GET", "/.well-known/restact") => {
                let entries: Vec<Value> = verbs
                    .iter()
                    .map(|(route, d)| {
                        let mut verb = json!({"name": "v", "kind": "function"});
                        if let (Some(d), true) = (d, mode != Mode::Omits) {
                            let shown = match mode {
                                Mode::EscapesMarkup => d.replace('<', "&lt;").replace('>', "&gt;"),
                                Mode::FoldsPlus => d.replace('+', " "),
                                Mode::FlattensNewline => d.replace('\n', " "),
                                Mode::DropsMultibyte => d.chars().filter(char::is_ascii).collect(),
                                _ => d.clone(),
                            };
                            verb["description"] = json!(shown);
                        }
                        json!({"route": route, "verb": verb})
                    })
                    .collect();
                Reply::json(200, discovery_doc(Value::Array(entries)))
            }
            ("POST", "/v1/modules") => {
                let route = req.query("verb").unwrap_or_default();
                let desc = req.query("description").filter(|d| !d.is_empty());
                verbs.retain(|(r, _)| *r != route);
                verbs.push((route, desc));
                Reply::empty(201)
            }
            ("PUT", p) if p.ends_with("/code") => {
                let route = p.trim_start_matches("/v1/").trim_end_matches("/code").to_string();
                if mode == Mode::LosesItOnCodePut {
                    for v in verbs.iter_mut().filter(|(r, _)| *r == route) {
                        v.1 = None;
                    }
                }
                Reply::empty(204)
            }
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

fn description_verdict(mode: Mode) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let srv = description_server(mode);
    run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())))
}

#[test]
fn verb_description_check_passes_a_faithful_server() {
    let rep = description_verdict(Mode::Faithful);
    assert_eq!(rep.tag("OPT/VERB-DESCRIPTION"), "PASS", "{}", rep.dump());
}

#[test]
fn verb_description_check_skips_a_server_that_omits_the_key() {
    let rep = description_verdict(Mode::Omits);
    assert_eq!(
        rep.tag("OPT/VERB-DESCRIPTION"),
        "SKIP",
        "a server that declines descriptions is exempt, never failed: {}",
        rep.dump()
    );
}

#[test]
fn verb_description_check_fails_each_mangling() {
    for mode in [
        Mode::EscapesMarkup,
        Mode::FoldsPlus,
        Mode::FlattensNewline,
        Mode::DropsMultibyte,
        Mode::LosesItOnCodePut,
    ] {
        let rep = description_verdict(mode);
        assert_eq!(
            rep.tag("OPT/VERB-DESCRIPTION"),
            "FAIL",
            "{mode:?} must be caught (mutation check): {}",
            rep.dump()
        );
    }
}

// ---- restact#808: verb schemas ------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum SchemaMode {
    Faithful,
    /// Clearing leaves `"inputSchema": null` behind.
    NullAfterClear,
    /// Clearing leaves `"inputSchema": {}` behind.
    EmptyAfterClear,
    /// A code-only PUT drops the declaration.
    LosesItOnCodePut,
}

type Decl = (Option<Value>, Option<Value>);

fn schema_server(mode: SchemaMode) -> stub::Stub {
    let verbs: Arc<Mutex<Vec<(String, Decl, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    serve(move |req: &Req| {
        let mut verbs = verbs.lock().unwrap();
        let parse = |k: &str| -> Result<Option<Value>, ()> {
            match req.query(k) {
                None => Ok(None),
                Some(t) if t.is_empty() => Ok(None),
                Some(t) => match serde_json::from_str::<Value>(&t) {
                    Ok(v) if v.is_object() || v.is_boolean() => Ok(Some(v)),
                    _ => Err(()),
                },
            }
        };
        match (req.method.as_str(), req.path()) {
            ("GET", "/.well-known/restact") => {
                let entries: Vec<Value> = verbs
                    .iter()
                    .map(|(route, (i, o), cleared)| {
                        let mut verb = json!({"name": "v", "kind": "function"});
                        let junk = |on: bool| match (on, mode) {
                            (true, SchemaMode::NullAfterClear) => Some(Value::Null),
                            (true, SchemaMode::EmptyAfterClear) => Some(json!({})),
                            _ => None,
                        };
                        if let Some(v) = i.clone().or_else(|| junk(*cleared)) {
                            verb["inputSchema"] = v;
                        }
                        if let Some(v) = o.clone() {
                            verb["outputSchema"] = v;
                        }
                        json!({"route": route, "verb": verb})
                    })
                    .collect();
                let mut doc = discovery_doc(Value::Array(entries));
                doc["service"]["features"] = json!(["verb-schemas", "code-management"]);
                Reply::json(200, doc)
            }
            ("POST", "/v1/modules") => {
                let route = req.query("verb").unwrap_or_default();
                let (Ok(i), Ok(o)) = (parse("input_schema"), parse("output_schema")) else {
                    return Reply {
                        status: 400,
                        content_type: "application/problem+json",
                        body: json!({"title": "bad", "restact_code": "invalid-input"}).to_string(),
                        location: None,
                        headers: Vec::new(),
                    };
                };
                let cleared = i.is_none() && o.is_none() && verbs.iter().any(|(r, ..)| *r == route);
                verbs.retain(|(r, ..)| *r != route);
                verbs.push((route, (i, o), cleared));
                Reply::empty(201)
            }
            ("GET", p) if p.ends_with("/meta") => {
                let route = p.trim_start_matches("/v1/").trim_end_matches("/meta");
                let d = verbs.iter().find(|(r, ..)| r == route).map(|(_, d, _)| d.clone()).unwrap_or_default();
                let mut verb = json!({"name": "v"});
                if let Some(v) = d.0 {
                    verb["inputSchema"] = v;
                }
                if let Some(v) = d.1 {
                    verb["outputSchema"] = v;
                }
                Reply::json(200, json!({ "verb": verb }))
            }
            ("PUT", p) if p.ends_with("/code") => {
                let route = p.trim_start_matches("/v1/").trim_end_matches("/code").to_string();
                if mode == SchemaMode::LosesItOnCodePut {
                    for v in verbs.iter_mut().filter(|(r, ..)| *r == route) {
                        v.1 = (None, None);
                    }
                }
                Reply::empty(204)
            }
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

fn schema_verdict(mode: SchemaMode) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let srv = schema_server(mode);
    run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())))
}

#[test]
fn verb_schemas_check_passes_a_faithful_server() {
    let rep = schema_verdict(SchemaMode::Faithful);
    assert_eq!(rep.tag("OPT/VERB-SCHEMAS-01"), "PASS", "{}", rep.dump());
}

#[test]
fn verb_schemas_check_fails_each_mangling() {
    for mode in [SchemaMode::NullAfterClear, SchemaMode::EmptyAfterClear, SchemaMode::LosesItOnCodePut] {
        let rep = schema_verdict(mode);
        assert_eq!(rep.tag("OPT/VERB-SCHEMAS-01"), "FAIL", "{mode:?} must be caught (mutation check): {}", rep.dump());
    }
}

// ---- T7: fixtures next to the binary (release.md 4.2, 16.9) -----------------------------------

/// Run a COPY of the runner placed at `<root>/bin/restact-conformance`, so `<exe>/../share/...` is
/// under the test's control. Fixtures are the four env vars removed by `run_conformance`'s baseline.
fn run_installed(base: &str, root: &std::path::Path, env: &[(&str, &str)]) -> stub::Report {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("restact-conformance");
    std::fs::copy(env!("CARGO_BIN_EXE_restact-conformance"), &exe).unwrap();
    let mut cmd = std::process::Command::new(&exe);
    for k in ["RESTACT_FIX_DEMO", "RESTACT_FIX_WC", "RESTACT_FIX_NET", "RESTACT_FIX_COUNTER", "RESTACT_CONFORMANCE_NO_SETUP"] {
        cmd.env_remove(k);
    }
    cmd.env("RESTACT_BASE_URL", base).current_dir(root);
    for (k, v) in env {
        cmd.env(k, v);
    }
    // A parallel test's fork can briefly hold the just-copied file open for writing (ETXTBSY): retry.
    let mut out = cmd.output();
    for _ in 0..50 {
        if !matches!(&out, Err(e) if e.raw_os_error() == Some(26)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        out = cmd.output();
    }
    stub::report_from(out.unwrap())
}

fn fixture_tree(root: &std::path::Path) {
    let d = root.join("share/restact-conformance/fixtures");
    std::fs::create_dir_all(&d).unwrap();
    for f in ["demo.wasm", "word_count.wasm", "netizen.wasm"] {
        std::fs::write(d.join(f), b"\0asm\x0d\0\x01\0").unwrap();
    }
}

#[test]
fn t7_fixtures_next_to_the_binary_are_found_when_the_env_is_unset() {
    let root = tempfile::tempdir().unwrap();
    fixture_tree(root.path());
    let srv = bare_server(discovery_doc(json!([])));
    let rep = run_installed(&srv.base, root.path(), &[]);
    assert!(
        !rep.stderr.contains("fixture path env RESTACT_FIX_DEMO is not set"),
        "with <exe>/../share/restact-conformance/fixtures/demo.wasm present the demo fixture must be found: {}",
        rep.dump()
    );
    assert!(
        !rep.stderr.contains("skipping fixture setup"),
        "fixture setup must not be skipped when the installed fixtures exist: {}",
        rep.dump()
    );
}

/// The write-scope cells find their three probes beside the binary with no variable set, so a release tarball runs them.
/// Each variable is looked up under its own installed file name; none may report "fixture path env ... is not set".
#[test]
fn t7_the_write_scope_probes_are_found_beside_the_binary_when_the_env_is_unset() {
    let root = tempfile::tempdir().unwrap();
    let d = root.path().join("share/restact-conformance/fixtures");
    std::fs::create_dir_all(&d).unwrap();
    // Distinct contents, so the deploy a cell sends shows which installed file its variable resolved to.
    for f in ["obj_probe_wscope_sdk.wasm", "obj_probe_sdk.wasm", "bytes_sdk.wasm"] {
        std::fs::write(d.join(f), format!("\0asm-{f}")).unwrap();
    }
    type Deploys = Arc<Mutex<Vec<(String, Vec<u8>)>>>;
    let deploys: Deploys = Arc::new(Mutex::new(Vec::new()));
    let seen = deploys.clone();
    let mut doc = discovery_doc(json!([]));
    // The publish cell is gated on eventing as well, so a host that advertises only write scope never reaches its deploy.
    doc["service"]["features"] = json!(["invocation-write-scope", "event-subscriptions"]);
    let srv = serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/v1/modules") => {
            seen.lock().unwrap().push((req.query("verb").unwrap_or_default(), req.body.clone()));
            Reply::json(201, json!({}))
        }
        _ => Reply::json(404, json!({"title": "not found"})),
    });
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("restact-conformance");
    std::fs::copy(env!("CARGO_BIN_EXE_restact-conformance"), &exe).unwrap();
    let mut cmd = std::process::Command::new(&exe);
    for k in ["RESTACT_FIX_OBJPROBE", "RESTACT_FIX_OBJPROBE_EVENT", "RESTACT_FIX_BYTES", "RESTACT_FIX_HTTP", "RESTACT_FIX_DEMO", "RESTACT_FIX_WC", "RESTACT_FIX_NET", "RESTACT_FIX_COUNTER", "RESTACT_CONFORMANCE_NO_SETUP"] {
        cmd.env_remove(k);
    }
    cmd.env("RESTACT_BASE_URL", &srv.base)
        .env("RESTACT_TOKEN_ALICE", "a")
        .env("RESTACT_TOKEN_BOB", "b")
        .env("RESTACT_CONFORMANCE_ONLY", "OPT/WSCOPE")
        .current_dir(root.path());
    // A parallel test's fork can briefly hold the just-copied file open for writing (ETXTBSY): retry.
    let mut out = cmd.output();
    for _ in 0..50 {
        if !matches!(&out, Err(e) if e.raw_os_error() == Some(26)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        out = cmd.output();
    }
    let rep = stub::report_from(out.unwrap());
    assert!(rep.verdicts.keys().any(|id| id.starts_with("OPT/WSCOPE-")), "the intercept did not fire: no write-scope cell ran\n{}", rep.dump());
    let body_of = |verb: &str| deploys.lock().unwrap().iter().find(|(v, _)| v == verb).map(|(_, b)| String::from_utf8_lossy(b).into_owned());
    assert_eq!(body_of("wsrow:act").as_deref(), Some("\0asm-obj_probe_wscope_sdk.wasm"), "the rows cell must deploy the base probe\n{}", rep.dump());
    assert_eq!(body_of("wspub:act").as_deref(), Some("\0asm-obj_probe_sdk.wasm"), "the publish cell must deploy the event probe\n{}", rep.dump());
    for var in ["RESTACT_FIX_OBJPROBE_EVENT", "RESTACT_FIX_OBJPROBE", "RESTACT_FIX_BYTES"] {
        let needle = format!("fixture path env {var} is not set");
        assert!(!rep.stderr.contains(&needle) && !rep.stdout.contains(&needle), "{var} was not found beside the binary\n{}", rep.dump());
    }
}

#[test]
fn t7_an_explicit_variable_wins_over_the_installed_fixture() {
    let root = tempfile::tempdir().unwrap();
    fixture_tree(root.path());
    let srv = bare_server(discovery_doc(json!([])));
    let missing = root.path().join("nope.wasm");
    let rep = run_installed(&srv.base, root.path(), &[("RESTACT_FIX_DEMO", missing.to_str().unwrap())]);
    assert!(
        rep.stderr.contains("RESTACT_FIX_DEMO") && rep.stderr.contains("unreadable"),
        "an explicit (even broken) RESTACT_FIX_DEMO must win, not fall back to the installed fixture: {}",
        rep.dump()
    );
}

#[test]
fn t7_without_variables_or_installed_fixtures_the_checks_still_skip() {
    let root = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let rep = run_installed(&srv.base, root.path(), &[]);
    assert_ne!(rep.code, Some(2), "{}", rep.dump());
    assert_eq!(rep.tag("CORE/METH-05"), "SKIP", "{}", rep.dump());
}

// ---- restact#879: per-check elapsed time and a slowest-10 footer, opt in -----------------------
//
// The default report is parsed by other tools, so it must not change. `RESTACT_CONFORMANCE_TIMING=1`
// is the opt-in:
//
// * every check line gets ` [<N> ms]` appended at the very end (after any `— reason` / `(reason)`);
// * after the `N passed, ...` summary line, a blank line then `slowest 10 checks:` then up to ten
//   rows `{N:>6} ms  {id}`, slowest first (ties by the order the checks ran).
//
// Exit code and the summary line are identical either way.

/// Fast everywhere except the one path `CORE/ADDR-01` alone posts to.
fn slow_addr_server() -> stub::Stub {
    let doc = discovery_doc(json!([]));
    serve(move |req: &Req| {
        if req.path() == "/v1/nocolon" {
            std::thread::sleep(std::time::Duration::from_millis(400));
            return Reply::json(400, json!({"title": "bad request"}));
        }
        match req.path() {
            "/.well-known/restact" => Reply::json(200, doc.clone()),
            p if p.starts_with("/v1/") && p.contains(':') => Reply {
                status: 404,
                content_type: "application/problem+json",
                body: json!({"title": "not found", "restact_code": "not-found", "restact_verb": "x"}).to_string(),
                location: None,
                headers: Vec::new(),
            },
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

fn verdict_lines(rep: &stub::Report) -> Vec<&str> {
    rep.stdout.lines().filter(|l| ["  PASS ", "  FAIL ", "  SKIP ", "  WARN "].iter().any(|p| l.starts_with(p))).collect()
}

fn summary_line(rep: &stub::Report) -> &str {
    rep.stdout.lines().find(|l| l.contains(" passed, ") && l.ends_with(" skipped")).unwrap_or("")
}

/// `Some(n)` when the line ends with ` [<n> ms]`.
fn trailing_ms(line: &str) -> Option<u64> {
    let inner = line.strip_suffix(" ms]")?;
    let (_, n) = inner.rsplit_once(" [")?;
    n.parse().ok()
}

fn timed_pair(dir: &std::path::Path) -> (stub::Report, stub::Report) {
    let srv = slow_addr_server();
    let env = with_all_fixtures(dir);
    let plain = run_conformance(&srv.base, &as_env(&env));
    let mut timed_env = as_env(&env);
    timed_env.push(("RESTACT_CONFORMANCE_TIMING", "1"));
    let timed = run_conformance(&srv.base, &timed_env);
    (plain, timed)
}

#[test]
fn timing_default_output_has_no_timing_text_and_pins_the_line_format() {
    let dir = tempfile::tempdir().unwrap();
    let (plain, _) = timed_pair(dir.path());
    assert!(!plain.stdout.contains(" ms]") && !plain.stdout.to_lowercase().contains("slowest"), "{}", plain.dump());
    assert!(!plain.stderr.to_lowercase().contains("slowest"), "{}", plain.dump());
    let lines = verdict_lines(&plain);
    // PASS: tag, id padded to 13, draft padded to 22, nothing after.
    let pass = lines.iter().find(|l| l.starts_with("  PASS CORE/ADDR-01")).copied().unwrap_or("MISSING");
    assert_eq!(pass, format!("  PASS {:<13} {:<22}", "CORE/ADDR-01", "core §Addressing"), "{}", plain.dump());
    // FAIL: ` — <reason>` after the padded draft (the stub has no verbs array to match here).
    let fail = lines.iter().find(|l| l.starts_with("  FAIL ")).copied().expect("the stub fails at least one check");
    let (head, reason) = fail.split_once(" — ").expect("a FAIL line carries ` — reason`");
    assert!(head.len() >= "  FAIL ".len() + 13 + 1 + 22 && !reason.is_empty(), "{fail:?}");
    // SKIP: ` (<reason>)` after the padded draft.
    let skip = lines.iter().find(|l| l.starts_with("  SKIP AUTHZ/CASCADE-FAILCLOSED")).copied().unwrap_or("MISSING");
    assert_eq!(
        skip,
        format!("  SKIP {:<13} {:<22} (no auth tokens (set RESTACT_TOKEN_ALICE/BOB))", "AUTHZ/CASCADE-FAILCLOSED", "objects §Object Binding"),
        "{}",
        plain.dump()
    );
    // The summary is the exact shape consumers see.
    let sum = summary_line(&plain);
    let shape = ["passed", "failed", "warned", "skipped"];
    let words: Vec<&str> = sum.split(", ").collect();
    let ok = words.len() == 4
        && words.iter().zip(shape).all(|(w, name)| {
            w.strip_suffix(name).and_then(|n| n.strip_suffix(' ')).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
    assert!(ok, "summary must match `^\\d+ passed, \\d+ failed, \\d+ warned, \\d+ skipped$`: {sum:?}\n{}", plain.dump());
}

#[test]
fn timing_opt_in_appends_elapsed_to_every_check_line() {
    let dir = tempfile::tempdir().unwrap();
    let (plain, timed) = timed_pair(dir.path());
    let (pl, tl) = (verdict_lines(&plain), verdict_lines(&timed));
    assert_eq!(pl.len(), tl.len(), "same checks run: {}", timed.dump());
    assert!(!tl.is_empty());
    for (p, t) in pl.iter().zip(tl.iter()) {
        let ms = trailing_ms(t).unwrap_or_else(|| panic!("no trailing ` [N ms]` on {t:?}\n{}", timed.dump()));
        let stem = t.strip_suffix(&format!(" [{ms} ms]")).unwrap();
        assert_eq!(stem, *p, "the timed line is the default line plus the suffix");
    }
    let addr = tl.iter().find(|l| l.contains("CORE/ADDR-01")).unwrap();
    assert!(trailing_ms(addr).unwrap() >= 400, "CORE/ADDR-01 waited 400 ms on the stub: {addr:?}");
}

#[test]
fn timing_opt_in_prints_a_slowest_ten_footer_after_the_summary() {
    let dir = tempfile::tempdir().unwrap();
    let (_, timed) = timed_pair(dir.path());
    let lines: Vec<&str> = timed.stdout.lines().collect();
    let sum = lines.iter().position(|l| l.contains(" passed, ") && l.ends_with(" skipped")).expect("summary line");
    let hdr = lines.iter().position(|l| *l == "slowest 10 checks:").unwrap_or_else(|| panic!("no `slowest 10 checks:` footer\n{}", timed.dump()));
    assert!(hdr > sum, "the footer follows the summary line");
    let rows: Vec<(u64, &str)> = lines[hdr + 1..]
        .iter()
        .map(|l| {
            let (n, id) = l.trim_start().split_once(" ms  ").unwrap_or_else(|| panic!("bad footer row {l:?}"));
            (n.parse().unwrap(), id)
        })
        .collect();
    assert!(!rows.is_empty() && rows.len() <= 10, "{rows:?}");
    assert_eq!(rows[0].1, "CORE/ADDR-01", "the deliberately slow check heads the list: {rows:?}");
    assert!(rows[0].0 >= 400, "{rows:?}");
    assert!(rows.windows(2).all(|w| w[0].0 >= w[1].0), "slowest first: {rows:?}");
}

#[test]
fn timing_changes_neither_the_exit_code_nor_the_summary_counts() {
    let dir = tempfile::tempdir().unwrap();
    let (plain, timed) = timed_pair(dir.path());
    assert_eq!(plain.code, timed.code, "{}", timed.dump());
    assert_ne!(summary_line(&plain), "", "{}", plain.dump());
    assert_eq!(summary_line(&plain), summary_line(&timed));
}

// ---- RD2: `--profile core` (restactd#811, Refs restact#40) -----------------------------------

/// Without the flag every check runs, each gated on discovery as before: the extension checks
/// are listed (as SKIP, their token not advertised). This anchors the profile test below: the
/// ids it expects to be absent are present here, so the profile test cannot pass vacuously.
#[test]
fn the_default_run_lists_extension_checks_as_skips() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let rep = run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())));
    for id in ["OPT/EVENT-PUBLISH", "OPT/OBJLIST-01", "CORE/DISC-03"] {
        assert!(rep.verdicts.contains_key(id), "the default run must list {id}: {}", rep.dump());
    }
    assert_eq!(rep.tag("OPT/EVENT-PUBLISH"), "SKIP", "{}", rep.dump());
}

#[test]
fn profile_core_runs_only_core_checks_and_lists_them() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let rep = run_conformance_args(&srv.base, &as_env(&with_all_fixtures(dir.path())), &["--profile", "core"]);
    assert_eq!(rep.tag("CORE/DISC-03"), "PASS", "a core check still runs under the profile: {}", rep.dump());
    assert!(rep.verdicts.len() >= 10, "the run lists the checks it ran: {}", rep.dump());
    // The intercept fired: the same ids are listed by the default run (see above).
    for id in ["OPT/EVENT-PUBLISH", "OPT/OBJLIST-01"] {
        assert!(!rep.verdicts.contains_key(id), "{id} is an extension check and must not be listed under --profile core: {}", rep.dump());
    }
    // Every printed label names the core as the defining document.
    for line in rep.stdout.lines().filter(|l| {
        let w = l.split_whitespace().next();
        matches!(w, Some("PASS" | "FAIL" | "SKIP" | "WARN"))
    }) {
        assert!(line.contains(" core §"), "a result line outside the core: {line}");
    }
}

#[test]
fn an_unknown_profile_exits_2_before_contacting_the_server() {
    // A dead base URL: if the runner tried discovery first it would still exit 2, but its stderr
    // would say it could not reach the server, not that the profile is unknown.
    let rep = run_conformance_args("http://127.0.0.1:1", &[], &["--profile", "nonsense"]);
    assert_eq!(rep.code, Some(2), "{}", rep.dump());
    assert!(rep.stderr.contains("nonsense"), "the usage error names the profile: {}", rep.stderr);
    assert!(!rep.stderr.contains("cannot reach"), "the profile is validated before any request: {}", rep.stderr);
}

#[test]
fn the_default_run_labels_checks_with_their_defining_document() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let rep = run_conformance(&srv.base, &as_env(&with_all_fixtures(dir.path())));
    let line = |id: &str| rep.stdout.lines().find(|l| l.split_whitespace().nth(1) == Some(id)).map(str::to_string).unwrap_or_default();
    assert!(line("CORE/DISC-03").contains(" core §Discovery"), "{}", rep.dump());
    assert!(line("OPT/OBJLIST-01").contains(" objects §Object collection listing"), "{}", rep.dump());
    assert!(line("OPT/EVENT-PUBLISH").contains(" events §"), "{}", rep.dump());
}

/// #811: the core requires `query-input`. A server whose discovery omits it fails the core profile
/// (the token is reported missing and its checks run instead of skipping); the default run still
/// skips those checks and reports no token failure.
#[test]
fn profile_core_fails_a_server_that_omits_a_core_token() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let fixtures = with_all_fixtures(dir.path());
    let env = as_env(&fixtures);
    let default = run_conformance(&srv.base, &env);
    // The `?input=` checks are core rules, so they run whatever the server advertises.
    assert_ne!(default.tag("CORE/QINPUT-01"), "SKIP", "the ?input= checks are not gated: {}", default.dump());
    assert_eq!(default.tag("CORE-TOKEN/query-input"), "MISSING", "only the profile checks the advertised tokens: {}", default.dump());
    assert!(
        !default.stdout.lines().any(|l| l.contains("FAIL") && l.contains("query-input")),
        "the default run must not fail for a missing token: {}",
        default.dump()
    );
    let core = run_conformance_args(&srv.base, &env, &["--profile", "core"]);
    assert_eq!(core.tag("CORE-TOKEN/query-input"), "FAIL", "the profile fails a missing core token: {}", core.dump());
    assert!(
        core.stdout.lines().any(|l| l.contains("FAIL") && l.contains("query-input")),
        "the profile names the missing core token: {}",
        core.dump()
    );
    assert_eq!(core.code, Some(1), "{}", core.dump());
}

// ---- base URL with a path prefix --------------------------------------------------------------

/// A server mounted under `/restact` that writes its references with the prefix. The runner must
/// join the paths it writes to the base once, and follow `Location` and `service.openapi` as
/// references, so no request leaves the prefix or doubles it.
#[test]
fn a_prefixed_base_is_requested_under_the_prefix_once_by_the_async_and_openapi_checks() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let srv = serve(move |req: &Req| {
        log.lock().unwrap().push(format!("{} {}", req.method, req.target));
        match (req.method.as_str(), req.path()) {
            ("GET", "/restact/.well-known/restact") => Reply::json(
                200,
                json!({
                    "service": {
                        "version": "0.1",
                        "consistency": "conditional",
                        "defaultCapabilities": {},
                        "features": ["async-operations", "openapi-document"],
                        "openapi": "/restact/openapi.json"
                    },
                    "verbs": []
                }),
            ),
            ("POST", "/restact/v1/conf:run") => Reply::located(202, "/restact/operations/1", json!({"name": "operations/1", "done": false})),
            ("GET", "/restact/operations/1") => Reply::json(200, json!({"done": true, "output": "polled"})),
            ("DELETE", "/restact/operations/1") => Reply::json(200, json!({})),
            ("GET", "/restact/openapi.json") => Reply::json(200, json!({"openapi": "3.1.0", "info": {"x-restact": {}}, "paths": {}})),
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let fixtures = with_all_fixtures(dir.path());
    let mut env = as_env(&fixtures);
    env.push(("RESTACT_CONFORMANCE_ONLY", "OPT/ASYNC-02,OPT/ASYNC-03,OPT/OPENAPI-01"));
    let rep = run_conformance(&format!("{}/restact/", srv.base), &env);
    for id in ["OPT/ASYNC-02", "OPT/ASYNC-03", "OPT/OPENAPI-01"] {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
    }
    let seen = seen.lock().unwrap();
    for want in ["GET /restact/operations/1", "DELETE /restact/operations/1", "GET /restact/openapi.json"] {
        assert!(seen.iter().any(|t| t == want), "no request {want:?}: {seen:?}");
    }
    for t in seen.iter() {
        let target = t.split_once(' ').unwrap().1;
        assert!(target.starts_with("/restact/") && !target.starts_with("/restact/restact"), "request left or doubled the prefix: {t}");
    }
}

// ---- #1447: machine-readable results, no colour off a terminal ---------------------------------

/// Text output to a pipe carries no ANSI escapes, so a harness can read the table as written.
#[test]
fn text_output_off_a_terminal_has_no_colour() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let out = run_conformance_raw(&srv.base, &as_env(&with_all_fixtures(dir.path())), &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("  PASS CORE/DISC-03 "), "{stdout}");
    assert!(!stdout.contains('\u{1b}'), "stdout is a pipe, so no colour escapes: {stdout:?}");
}

/// `--format json` prints one JSON object per check and nothing else on stdout; each object agrees
/// with the text run's verdict, and the exit code is the same.
#[test]
fn format_json_prints_one_object_per_check_matching_the_text_run() {
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let env = with_all_fixtures(dir.path());
    let text = run_conformance(&srv.base, &as_env(&env));
    // Timing is on so a footer leaking into the JSON stream would fail the parse below.
    let mut json_env = as_env(&env);
    json_env.push(("RESTACT_CONFORMANCE_TIMING", "1"));
    let out = run_conformance_raw(&srv.base, &json_env, &["--format", "json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut seen = std::collections::HashMap::new();
    for line in stdout.lines() {
        let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("not a JSON line ({e}): {line:?}\n{stdout}"));
        let id = v["id"].as_str().unwrap_or_else(|| panic!("no string id: {line}")).to_string();
        let result = v["result"].as_str().unwrap_or_else(|| panic!("no string result: {line}")).to_string();
        assert!(["PASS", "FAIL", "WARN", "SKIP"].contains(&result.as_str()), "{line}");
        // The detail is the bare reason: the table line ends ` — <reason>` or ` (<reason>)` around it.
        let table = text.detail(&id);
        match v["detail"].as_str() {
            None => assert!(result == "PASS" && v["detail"].is_null(), "only a PASS has no detail: {line}"),
            Some(d) => assert!(
                !d.is_empty() && (table.ends_with(&format!(" — {d}")) || table.ends_with(&format!(" ({d})"))),
                "{id}: JSON detail {d:?} is not the table's reason in {table:?}"
            ),
        }
        assert!(seen.insert(id.clone(), result).is_none(), "{id} listed twice");
    }
    assert_eq!(seen.len(), text.verdicts.len(), "the same checks as the text run:\n{stdout}\n{}", text.dump());
    for (id, (tag, _)) in &text.verdicts {
        assert_eq!(seen.get(id), Some(tag), "{id}");
    }
    assert_eq!(seen.get("CORE/DISC-03").map(String::as_str), Some("PASS"), "{stdout}");
    assert!(seen.values().any(|r| r == "FAIL"), "the stub fails at least one check");
    assert_eq!(out.status.code(), text.code, "the exit code does not depend on the format");
}

// ---- OPT/JS-COMPOSE-DENY gate ------------------------------------------------------------------

/// A stub that runs JavaScript and Python and, when `composition` is off, grants a script no `compose`: the
/// call answers `501`, as the draft's capability rules allow. With it on, the undeclared call is
/// the `403` `not-declared` the check wants.
fn script_compose_server(composition: bool) -> stub::Stub {
    let mut features = vec!["source-languages"];
    if composition {
        features.push("composition");
    }
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(features);
    doc["service"]["acceptedSourceLanguages"] = json!(["text/javascript", "text/x-python"]);
    serve(move |req: &Req| match req.path() {
        "/.well-known/restact" => Reply::json(200, doc.clone()),
        "/v1/modules" => Reply::json(201, json!({})),
        "/v1/jsx-nc:go" | "/v1/pyx-nc:go" if composition => Reply::json(403, json!({"title": "forbidden", "restact_code": "not-declared"})),
        "/v1/jsx-nc:go" | "/v1/pyx-nc:go" => Reply::json(501, json!({"title": "unsupported", "restact_code": "unsupported-feature"})),
        _ => Reply::json(404, json!({"title": "not found"})),
    })
}

#[test]
fn script_compose_deny_skips_when_composition_is_not_advertised() {
    let dir = tempfile::tempdir().unwrap();
    let env = with_all_fixtures(dir.path());
    let srv = script_compose_server(false);
    let r = run_conformance(&srv.base, &as_env(&env));
    for id in ["OPT/JS-COMPOSE-DENY", "OPT/PY-COMPOSE-DENY"] {
        assert_eq!(r.tag(id), "SKIP", "{id}\n{}", r.dump());
        assert!(r.detail(id).contains("composition"), "{id}\n{}", r.dump());
    }
}

#[test]
fn script_compose_deny_runs_when_composition_is_advertised() {
    let dir = tempfile::tempdir().unwrap();
    let env = with_all_fixtures(dir.path());
    let srv = script_compose_server(true);
    let r = run_conformance(&srv.base, &as_env(&env));
    for id in ["OPT/JS-COMPOSE-DENY", "OPT/PY-COMPOSE-DENY"] {
        assert_eq!(r.tag(id), "PASS", "{id}\n{}", r.dump());
    }
}

// ---- composing checks gated on `composition` ----------------------------------------------------

type Seen = Arc<Mutex<Vec<String>>>;

fn seen_has(seen: &Seen, needle: &str) -> bool {
    seen.lock().unwrap().iter().any(|l| l.contains(needle))
}

fn seen_dump(seen: &Seen) -> String {
    seen.lock().unwrap().join("\n")
}

/// The checks under test authenticate as alice and bob. `only` is a prefix filter, so a run also
/// includes sibling checks whose ids extend it (`-PY`, `-NO-MINT`).
fn compose_run(srv: &stub::Stub, only: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = with_all_fixtures(dir.path());
    let mut env = as_env(&fixtures);
    env.push(("RESTACT_TOKEN_ALICE", "alice-tok"));
    env.push(("RESTACT_TOKEN_BOB", "bob-tok"));
    env.push(("RESTACT_CONFORMANCE_ONLY", only));
    run_conformance(&srv.base, &env)
}

fn compose_doc(composition: bool, extra: &[&str]) -> Value {
    compose_doc_for(composition, extra, &["text/javascript", "text/x-python"])
}

/// A leg test advertises only the language under test, so the other language's sibling check skips
/// and cannot satisfy this one's request assertions.
fn compose_doc_for(composition: bool, extra: &[&str], langs: &[&str]) -> Value {
    let mut features = vec!["source-languages", "delegated-tokens"];
    features.extend_from_slice(extra);
    if composition {
        features.push("composition");
    }
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(features);
    doc["service"]["acceptedSourceLanguages"] = json!(langs);
    doc
}

// Whole-check gates: the check's composed hops are its subject, so a server without `composition`
// skips it and sees none of its composing requests.

/// Accepts every deploy; a non-owner is refused `403` at the composed hop, the owner gets `200`.
fn chain_server(composition: bool, seen: Seen) -> stub::Stub {
    let doc = compose_doc(composition, &["readers-matchers", "runs-as-owner"]);
    serve(move |req: &Req| {
        seen.lock().unwrap().push(format!("{} {}", req.method, req.target));
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/v1/modules") => Reply::json(201, json!({})),
            ("POST", "/v1/jschain:outer" | "/v1/pychain:outer") if req.header("authorization") == Some("Bearer bob-tok") => {
                Reply::json(403, json!({"title": "forbidden", "restact_code": "forbidden"}))
            }
            ("POST", "/v1/jschain:outer" | "/v1/pychain:outer") => Reply::json(200, json!("inner")),
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

/// (check id, a request the check makes once it has started composing, a request every run of it makes).
const WHOLE_GATED: [(&str, &str, &str); 4] = [
    ("AUTHZ/JS-COMPOSE-CALLER", "jschain:", "verb=jschain:inner"),
    ("AUTHZ/PY-COMPOSE-CALLER", "pychain:", "verb=pychain:inner"),
    ("AUTHZ/READERS-COMPOSE", "rdchain:", "confrdc/ws"),
    ("AUTHZ/DELEG-BOUND-NOT-FORGEABLE", "dgbf:", "/v1/tokens/grants"),
];

fn whole_gate_skips_without_composition(i: usize) {
    let (id, composing, _) = WHOLE_GATED[i];
    let seen: Seen = Arc::default();
    let srv = chain_server(false, seen.clone());
    let r = compose_run(&srv, id);
    assert_eq!(r.tag(id), "SKIP", "{id}\n{}", r.dump());
    assert!(r.detail(id).contains("composition"), "{id}\n{}", r.dump());
    assert!(!seen_has(&seen, composing), "{id} composed anyway:\n{}", seen_dump(&seen));
}

fn whole_gate_runs_with_composition(i: usize) {
    let (id, _, started) = WHOLE_GATED[i];
    let seen: Seen = Arc::default();
    let srv = chain_server(true, seen.clone());
    let r = compose_run(&srv, id);
    assert_ne!(r.tag(id), "SKIP", "{id}\n{}", r.dump());
    assert!(seen_has(&seen, started), "{id} never reached the server:\n{}", seen_dump(&seen));
    if id.contains("COMPOSE-CALLER") {
        assert_eq!(r.tag(id), "PASS", "{id}\n{}", r.dump());
    }
}

#[test]
fn js_compose_caller_skips_without_composition() {
    whole_gate_skips_without_composition(0);
}

#[test]
fn js_compose_caller_runs_with_composition() {
    whole_gate_runs_with_composition(0);
}

#[test]
fn py_compose_caller_skips_without_composition() {
    whole_gate_skips_without_composition(1);
}

#[test]
fn py_compose_caller_runs_with_composition() {
    whole_gate_runs_with_composition(1);
}

#[test]
fn readers_compose_skips_without_composition() {
    whole_gate_skips_without_composition(2);
}

#[test]
fn readers_compose_runs_with_composition() {
    whole_gate_runs_with_composition(2);
}

#[test]
fn deleg_bound_not_forgeable_skips_without_composition() {
    whole_gate_skips_without_composition(3);
}

#[test]
fn deleg_bound_not_forgeable_runs_with_composition() {
    whole_gate_runs_with_composition(3);
}

// Leg gates: only the composed hop needs `composition`. Without it the check still runs and passes,
// and the hop is neither deployed (a deploy that names `calls=`) nor invoked.

fn pairwise_id(owner: &str, who: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut out = String::new();
    for salt in 0..2u8 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (salt, owner, who).hash(&mut h);
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// A server that reads identity: alice and bob bearers, one delegated token (alice's, with bob as the actor),
/// verbs owned by whoever deployed their object, and a composed hop only when `composition` is on.
/// `real` serves names (`identity-real`), else a pairwise identifier per (owner, caller).
fn identity_server(real: bool, composition: bool, langs: &[&str], seen: Seen) -> stub::Stub {
    let mut extra = vec!["identity-actor"];
    extra.push(if real { "identity-real" } else { "identity-subject-kind" });
    let doc = compose_doc_for(composition, &extra, langs);
    let owners: Mutex<std::collections::HashMap<String, String>> = Mutex::default();
    let who = |req: &Req| -> Option<(&'static str, Option<&'static str>)> {
        match req.header("authorization") {
            Some("Bearer alice-tok") => Some(("alice", None)),
            Some("Bearer bob-tok") => Some(("bob", None)),
            Some("Bearer dtok") => Some(("alice", Some("bob"))),
            _ => None,
        }
    };
    let read = move |owner: &str, name: &str| if real { name.to_string() } else { pairwise_id(owner, name) };
    let no_store = |r: Reply| r.with_header("cache-control", "no-store");
    serve(move |req: &Req| {
        seen.lock().unwrap().push(format!("{} {}", req.method, req.target));
        let path = req.path();
        let caller = who(req);
        match (req.method.as_str(), path) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/v1/modules") => {
                let verb = req.query("verb").unwrap_or_default();
                if req.query("calls").is_some() && !composition {
                    return Reply::json(501, json!({"title": "unsupported", "restact_code": "unsupported-feature"}));
                }
                let obj = verb.split(':').next().unwrap_or("").to_string();
                owners.lock().unwrap().insert(obj, caller.map(|c| c.0).unwrap_or("").to_string());
                Reply::json(201, json!({}))
            }
            ("PUT", _) => Reply::empty(204),
            ("POST", "/v1/tokens/grants") => no_store(Reply::json(201, json!({"id": "g1"}))),
            ("POST", "/v1/tokens/exchange") => Reply::json(200, json!({"access_token": "dtok"})),
            ("DELETE", p) if p.starts_with("/v1/tokens/grants/") => no_store(Reply::empty(204)),
            ("POST", p) if p.starts_with("/v1/") && p.contains(':') => {
                let (obj, verb) = p["/v1/".len()..].split_once(':').unwrap_or_default();
                let Some(owner) = owners.lock().unwrap().get(obj).cloned() else {
                    return Reply::json(404, json!({"title": "not found"}));
                };
                let is_hop = verb == "hop" || (verb == "run" && obj.ends_with('h'));
                if is_hop && !composition {
                    return Reply::json(501, json!({"title": "unsupported", "restact_code": "unsupported-feature"}));
                }
                let subject = caller.map(|c| read(&owner, c.0));
                let actor = caller.and_then(|c| c.1).map(|a| if real { a.to_string() } else { "delegated".to_string() });
                let probe = json!({"s": subject, "a": actor});
                match verb {
                    "hop" => {
                        // The cross-owner hop: the composed verb belongs to bob.
                        let inner = caller.map(|c| read("bob", c.0)).unwrap_or_else(|| "anon".to_string());
                        Reply::json(200, json!(format!("{}|{inner}", subject.unwrap_or_else(|| "anon".to_string()))))
                    }
                    "run" if obj.ends_with('h') => Reply::json(200, json!({"o": probe, "i": probe.to_string()})),
                    "run" => Reply::json(200, probe),
                    "s" => Reply::json(200, json!(subject.unwrap_or_else(|| "anon".to_string()))),
                    _ => Reply::json(200, json!({"s": subject, "k": if real { "real" } else { "pairwise" }, "c": null})),
                }
            }
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

const JS: &str = "text/javascript";
const PY: &str = "text/x-python";

/// What a leg-gate test pins: the check, the language it advertises, an invocation the check makes
/// apart from the hop, and the hop's own invocation.
struct Leg {
    id: &'static str,
    lang: &'static str,
    real: bool,
    non_hop: &'static str,
    hop: &'static str,
}

/// An invocation, not a deploy: a deploy's `verb=` query names the same route.
fn posted(seen: &Seen, needle: &str) -> bool {
    seen.lock().unwrap().iter().any(|l| l.starts_with("POST /v1/") && !l.starts_with("POST /v1/modules") && l.contains(needle))
}

fn leg_gate_without_composition(leg: &Leg) {
    let seen: Seen = Arc::default();
    let srv = identity_server(leg.real, false, &[leg.lang], seen.clone());
    let r = compose_run(&srv, leg.id);
    assert_eq!(r.tag(leg.id), "PASS", "{} must run without the hop\n{}\n{}", leg.id, r.dump(), seen_dump(&seen));
    assert!(posted(&seen, leg.non_hop), "{} never reached its non-hop legs:\n{}", leg.id, seen_dump(&seen));
    assert!(!seen_has(&seen, "calls="), "{} deployed a composing verb:\n{}", leg.id, seen_dump(&seen));
    assert!(!posted(&seen, leg.hop), "{} invoked the hop:\n{}", leg.id, seen_dump(&seen));
}

fn leg_gate_with_composition(leg: &Leg) {
    let seen: Seen = Arc::default();
    let srv = identity_server(leg.real, true, &[leg.lang], seen.clone());
    let r = compose_run(&srv, leg.id);
    assert_eq!(r.tag(leg.id), "PASS", "{}\n{}\n{}", leg.id, r.dump(), seen_dump(&seen));
    assert!(seen_has(&seen, "calls="), "{} never deployed the composing verb:\n{}", leg.id, seen_dump(&seen));
    assert!(posted(&seen, leg.hop), "{} never invoked the hop:\n{}", leg.id, seen_dump(&seen));
}

const DELEG_ACTOR: Leg = Leg { id: "AUTHZ/DELEG-ACTOR", lang: JS, real: true, non_hop: "/v1/dgac", hop: "h:run" };
const DELEG_ACTOR_PY: Leg = Leg { id: "AUTHZ/DELEG-ACTOR-PY", lang: PY, real: true, non_hop: "/v1/dgacpy", hop: "h:run" };
const PAIRWISE: Leg = Leg { id: "IDENT/PAIRWISE", lang: JS, real: false, non_hop: ":one", hop: ":hop" };
const PAIRWISE_PY: Leg = Leg { id: "IDENT/PAIRWISE-PY", lang: PY, real: false, non_hop: ":one", hop: ":hop" };

#[test]
fn deleg_actor_runs_without_the_hop_when_composition_is_not_advertised() {
    leg_gate_without_composition(&DELEG_ACTOR);
}

#[test]
fn deleg_actor_runs_the_hop_when_composition_is_advertised() {
    leg_gate_with_composition(&DELEG_ACTOR);
}

#[test]
fn deleg_actor_py_runs_without_the_hop_when_composition_is_not_advertised() {
    leg_gate_without_composition(&DELEG_ACTOR_PY);
}

#[test]
fn deleg_actor_py_runs_the_hop_when_composition_is_advertised() {
    leg_gate_with_composition(&DELEG_ACTOR_PY);
}

#[test]
fn ident_pairwise_runs_without_the_hop_when_composition_is_not_advertised() {
    leg_gate_without_composition(&PAIRWISE);
}

#[test]
fn ident_pairwise_runs_the_hop_when_composition_is_advertised() {
    leg_gate_with_composition(&PAIRWISE);
}

#[test]
fn ident_pairwise_py_runs_without_the_hop_when_composition_is_not_advertised() {
    leg_gate_without_composition(&PAIRWISE_PY);
}

#[test]
fn ident_pairwise_py_runs_the_hop_when_composition_is_advertised() {
    leg_gate_with_composition(&PAIRWISE_PY);
}

// ---- webhook receivers deploy runs_as only with runs-as-owner (restactd#1937) -------------------

/// Advertises HTTP verbs and webhook verification, with or without `runs-as-owner`. Without it, a
/// deploy naming `runs_as` is refused `400`, as the draft's unrecognized-parameter rule requires. A
/// deployed receiver answers a non-POST method `405` and every POST `403` `signature-invalid`
/// `missing-header`.
fn webhook_server(runs_as_owner: bool, deploys: Arc<Mutex<Vec<String>>>) -> stub::Stub {
    let mut features = vec!["verb-http-handler", "webhook-verification"];
    if runs_as_owner {
        features.push("runs-as-owner");
    }
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(features);
    serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/v1/modules") => {
            deploys.lock().unwrap().push(req.target.clone());
            if !runs_as_owner && req.target.contains("runs_as") {
                Reply::json(400, json!({"title": "bad request", "restact_code": "invalid-input", "detail": "unrecognized parameter runs_as"}))
            } else {
                Reply::json(201, json!({}))
            }
        }
        ("PUT", p) if p.starts_with("/v1/confsecrets/") => Reply::json(201, json!({})),
        ("POST", p) if p.ends_with(":recv") => Reply::json(
            403,
            json!({"title": "forbidden", "restact_code": "signature-invalid", "detail": "this route accepts only signed deliveries: missing-header"}),
        ),
        (_, p) if p.ends_with(":recv") => Reply::json(405, json!({"title": "method not allowed"})).with_header("allow", "POST"),
        _ => Reply::json(404, json!({"title": "not found"})),
    })
}

fn webhook_run(srv: &stub::Stub, only: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let mut fixtures = with_all_fixtures(dir.path());
    fixtures.push(("RESTACT_FIX_HTTP", dummy_fixture(dir.path(), "http.wasm")));
    let mut env = as_env(&fixtures);
    env.push(("RESTACT_CONFORMANCE_WEBHOOK_SECRET_PATH", "confsecrets"));
    env.push(("RESTACT_CONFORMANCE_WEBHOOK_OWNER", "alice"));
    env.push(("RESTACT_CONFORMANCE_ONLY", only));
    run_conformance(&srv.base, &env)
}

fn webhook_deploys_runs_as(runs_as_owner: bool) {
    let deploys: Arc<Mutex<Vec<String>>> = Arc::default();
    let srv = webhook_server(runs_as_owner, deploys.clone());
    let r = webhook_run(&srv, "OPT/WEBHOOK-");
    // METHOD needs no signature, so against this stub it passes once its deploy is accepted.
    assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "PASS", "{}", r.dump());
    // Each scheme check gets past its deploy and its first refusal; this stub refuses every POST the same way, so the
    // second refusal is where it stops.
    for id in ["OPT/WEBHOOK-GITHUB", "OPT/WEBHOOK-STRIPE", "OPT/WEBHOOK-SLACK", "OPT/WEBHOOK-STANDARD"] {
        assert!(r.detail(id).contains("a signature made with another key"), "{id} stopped early:\n{}", r.dump());
    }
    let seen = deploys.lock().unwrap().clone();
    assert_eq!(seen.len(), 5, "one deploy per check: {seen:?}");
    for t in &seen {
        assert_eq!(t.contains("runs_as=owner"), runs_as_owner, "{t}");
    }
}

#[test]
fn webhook_checks_send_no_runs_as_without_runs_as_owner() {
    webhook_deploys_runs_as(false);
}

#[test]
fn webhook_checks_send_runs_as_owner_when_advertised() {
    webhook_deploys_runs_as(true);
}

// ---- webhook receivers: random key, narrow grants, teardown --------------------

/// Every request the webhook stub saw, in order: method, target, body.
type WhLog = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;

#[derive(Clone, Copy, PartialEq)]
enum WhMode {
    /// A receiver that refuses every POST as unsigned, so each scheme check fails.
    Refuse,
    /// A GitHub-scheme receiver that verifies the signature with the stored secret's text, so that check passes.
    Verify,
    /// The deploy is refused after the secret was written.
    DeployRefused,
    /// The verb's DELETE answers 500; everything else works.
    VerbDeleteFails,
}

fn hex_of(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn b64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for ch in s.trim_end_matches('=').bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    out
}

/// The key bytes a stored secret value encodes: a hex or base64 text, or `whsec_` plus base64.
fn secret_key_bytes(value: &str) -> Vec<u8> {
    let v = value.strip_prefix("whsec_").unwrap_or(value);
    if v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
        (0..32).map(|i| u8::from_str_radix(&v[2 * i..2 * i + 2], 16).unwrap()).collect()
    } else {
        b64_decode(v)
    }
}

fn webhook_stub(mode: WhMode) -> (stub::Stub, WhLog) {
    use hmac::{Hmac, KeyInit, Mac};
    let log: WhLog = Arc::default();
    let log2 = log.clone();
    let secrets: Mutex<std::collections::HashMap<String, String>> = Mutex::default();
    let delivered: Mutex<Vec<String>> = Mutex::default();
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(["verb-http-handler", "webhook-verification", "runs-as-owner"]);
    let refuse = |why: &str| {
        Reply::json(403, json!({"title": "forbidden", "restact_code": "signature-invalid", "detail": format!("this route accepts only signed deliveries: {why}")}))
    };
    let srv = serve(move |req: &Req| {
        log2.lock().unwrap().push((req.method.clone(), req.target.clone(), req.body.clone()));
        if let Some(id) = req.header("webhook-id").filter(|i| !i.is_empty()) {
            log2.lock().unwrap().push(("HDR".into(), "webhook-id".into(), id.as_bytes().to_vec()));
        }
        let deleted = req.method == "DELETE";
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/v1/modules") if mode == WhMode::DeployRefused => {
                Reply::json(400, json!({"title": "bad request", "restact_code": "invalid-input", "detail": "refused"}))
            }
            ("POST", "/v1/modules") => Reply::json(201, json!({})),
            ("PUT", p) if p.starts_with("/v1/confsecrets/") => {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                secrets.lock().unwrap().insert(p.to_string(), v["value"].as_str().unwrap_or("").to_string());
                Reply::json(201, json!({}))
            }
            (_, p) if deleted && p.ends_with("/code") && mode == WhMode::VerbDeleteFails => Reply::json(500, json!({"title": "boom"})),
            (_, p) if deleted && (p.ends_with("/code") || p.starts_with("/v1/confsecrets/")) => Reply::empty(204),
            ("POST", p) if p.ends_with(":recv") && mode == WhMode::Verify && p.contains("confwh-github") => {
                let Some(sig) = req.header("x-hub-signature-256") else { return refuse("missing-header") };
                let secret_path = format!("/v1/confsecrets/{}", p.trim_start_matches("/v1/").trim_end_matches(":recv"));
                let key = secrets.lock().unwrap().get(&secret_path).cloned().unwrap_or_default();
                let mut m = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(key.as_bytes()).unwrap();
                m.update(&req.body);
                if sig != format!("sha256={}", hex_of(&m.finalize().into_bytes())) {
                    return refuse("signature does not match");
                }
                let mut seen = delivered.lock().unwrap();
                if seen.contains(&sig.to_string()) {
                    return Reply::empty(200).with_header("restact-webhook-replay", "1");
                }
                seen.push(sig.to_string());
                let ops: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                Reply { content_type: "text/plain", body: ops[0]["value"].as_str().unwrap_or("").to_string(), ..Reply::empty(200) }
            }
            ("POST", p) if p.ends_with(":recv") => refuse("missing-header"),
            (_, p) if p.ends_with(":recv") => Reply::json(405, json!({"title": "method not allowed"})).with_header("allow", "POST"),
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    });
    (srv, log)
}

fn wh_entries(log: &WhLog) -> Vec<(String, String, Vec<u8>)> {
    log.lock().unwrap().clone()
}

fn wh_pos(log: &[(String, String, Vec<u8>)], method: &str, path_has: &str) -> Option<usize> {
    log.iter().position(|(m, t, _)| m == method && t.split('?').next().unwrap_or("").contains(path_has))
}

const WH_CHECKS: [(&str, &str); 5] = [
    ("OPT/WEBHOOK-GITHUB", "confwh-github"),
    ("OPT/WEBHOOK-STRIPE", "confwh-stripe"),
    ("OPT/WEBHOOK-SLACK", "confwh-slack"),
    ("OPT/WEBHOOK-STANDARD", "confwh-standardwebhooks"),
    ("OPT/WEBHOOK-METHOD", "confwhmethod"),
];

/// The value written to each secret in a run, by secret name.
fn wh_keys(log: &[(String, String, Vec<u8>)]) -> Vec<(String, String)> {
    log.iter()
        .filter(|(m, t, _)| m == "PUT" && t.starts_with("/v1/confsecrets/"))
        .map(|(_, t, b)| {
            let v: Value = serde_json::from_slice(b).unwrap();
            (t.trim_start_matches("/v1/confsecrets/").to_string(), v["value"].as_str().unwrap().to_string())
        })
        .collect()
}

#[test]
fn webhook_keys_are_32_random_bytes_and_not_derivable_from_the_deliveries() {
    let mut runs = Vec::new();
    for _ in 0..2 {
        let (srv, log) = webhook_stub(WhMode::Refuse);
        let r = webhook_run(&srv, "OPT/WEBHOOK-");
        assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "PASS", "{}", r.dump());
        runs.push(wh_entries(&log));
    }
    let (a, b) = (wh_keys(&runs[0]), wh_keys(&runs[1]));
    assert_eq!(a.len(), 5, "one key per check: {a:?}");
    assert_eq!(b.len(), 5, "one key per check in the second run: {b:?}");
    for ((name, va), (_, vb)) in a.iter().zip(&b) {
        assert_eq!(secret_key_bytes(va).len(), 32, "{name}: not 32 bytes of key: {va}");
        assert_ne!(va, vb, "{name}: the same key in two runs");
        for v in [va, vb] {
            for leak in ["conformance", "padding", "webhook-key", "httpv"] {
                assert!(!v.contains(leak), "{name}: key text is a non-random key ({leak}): {v}");
            }
        }
    }
    // The markers and ids a delivery carries stay unique per run and say nothing of the key.
    let mut markers = Vec::new();
    for log in &runs {
        let keys = wh_keys(log);
        let mut seen = 0;
        for (m, t, body) in log {
            if m != "POST" || !t.split('?').next().unwrap_or("").ends_with(":recv") || body.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(body).into_owned();
            let name = t.trim_start_matches("/v1/").split(':').next().unwrap().to_string();
            let key = &keys.iter().find(|(n, _)| *n == name).unwrap().1;
            let raw = secret_key_bytes(key);
            for needle in [key.clone(), key.trim_start_matches("whsec_").to_string(), hex_of(&raw), hex_of(&raw[..8]), hex_of(&raw[..4])] {
                if !needle.is_empty() {
                    assert!(!text.contains(&needle), "{name}: a delivery body carries key material: {text}");
                }
            }
            if let Some(i) = text.find("ran:") {
                let marker = text[i..].split('"').next().unwrap().to_string();
                // ran:httpv-<scheme>-<pid>-<nanos>: neither number may show in the stored key. A needle shorter than
                // seven characters is skipped, since a random 64-character key could hold it by chance.
                let mut parts = marker.rsplitn(3, '-');
                let (nanos, pid) = (parts.next().unwrap(), parts.next().unwrap());
                for num in [nanos.parse::<u128>().unwrap(), pid.parse::<u128>().unwrap()] {
                    for needle in [num.to_string(), format!("{num:x}")].into_iter().filter(|n| n.len() >= 7) {
                        for hay in [key.as_str(), hex_of(&raw).as_str()] {
                            assert!(!hay.contains(&needle), "{name}: the key carries the marker's pid or timestamp {needle}: {hay}");
                        }
                    }
                }
                markers.push(marker);
                seen += 1;
            }
        }
        assert!(seen > 0, "no delivery carried a ran: marker: the checks never reached a delivery");
    }
    let (m0, m1) = (&markers[..markers.len() / 2], &markers[markers.len() / 2..]);
    assert!(m0.iter().all(|m| !m1.contains(m)), "a ran: marker repeated across runs: {markers:?}");
}

#[test]
fn webhook_standard_message_id_is_unique_per_run_and_says_nothing_of_the_key() {
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (srv, log) = webhook_stub(WhMode::Refuse);
        let r = webhook_run(&srv, "OPT/WEBHOOK-STANDARD");
        assert_eq!(r.tag("OPT/WEBHOOK-STANDARD"), "FAIL", "{}", r.dump());
        let entries = wh_entries(&log);
        let keys = wh_keys(&entries);
        let raw = secret_key_bytes(&keys[0].1);
        assert_eq!(raw.len(), 32, "the standard-webhooks key is not 32 bytes: {}", keys[0].1);
        let run_ids: Vec<String> = entries.iter().filter(|(m, ..)| m == "HDR").map(|(_, _, b)| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(!run_ids.is_empty(), "no delivery carried a webhook-id");
        for id in &run_ids {
            for needle in [hex_of(&raw), hex_of(&raw[..8]), keys[0].1.trim_start_matches("whsec_").to_string()] {
                assert!(!id.contains(&needle), "the webhook-id carries key material: {id}");
            }
        }
        ids.push(run_ids[0].clone());
    }
    assert_ne!(ids[0], ids[1], "the webhook-id repeated across runs");
}

#[test]
fn webhook_receivers_deploy_with_object_and_compose_denied() {
    let (srv, log) = webhook_stub(WhMode::Refuse);
    let r = webhook_run(&srv, "OPT/WEBHOOK-");
    assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "PASS", "{}", r.dump());
    let deploys: Vec<String> = wh_entries(&log).into_iter().filter(|(m, t, _)| m == "POST" && t.starts_with("/v1/modules")).map(|(_, t, _)| t).collect();
    assert_eq!(deploys.len(), 5, "{deploys:?}");
    for t in &deploys {
        assert!(t.contains("object=deny"), "a receiver deployed with the default object grant: {t}");
        assert!(t.contains("compose=deny"), "a receiver deployed with the default compose grant: {t}");
        assert!(t.contains("http=true") && t.contains("verify="), "the deploy lost its webhook parameters: {t}");
    }
}

/// Asserts the verb and the secret were deleted after the check's last request to its receiver route, and
/// returns the positions of the verb delete and the secret delete.
fn assert_torn_down(log: &[(String, String, Vec<u8>)], route_name: &str, ctx: &str) -> (usize, usize) {
    let recv = format!("/v1/{route_name}:recv");
    let last_delivery = log
        .iter()
        .rposition(|(_, t, _)| t.split('?').next() == Some(recv.as_str()))
        .unwrap_or_else(|| panic!("{ctx}: the check never sent a request to {recv}"));
    let del_secret = wh_pos(log, "DELETE", &format!("/v1/confsecrets/{route_name}"));
    let del_verb = wh_pos(log, "DELETE", &format!("{recv}/code"));
    let (Some(secret), Some(verb)) = (del_secret, del_verb) else {
        panic!("{ctx}: teardown incomplete for {route_name}: verb delete {del_verb:?}, secret delete {del_secret:?}")
    };
    assert!(secret > last_delivery, "{ctx}: the secret {route_name} was deleted before the check finished");
    assert!(verb > last_delivery, "{ctx}: the verb {route_name}:recv was deleted before the check finished");
    (verb, secret)
}

#[test]
fn webhook_checks_delete_the_verb_and_the_secret_after_a_failing_check() {
    let (srv, log) = webhook_stub(WhMode::Refuse);
    let r = webhook_run(&srv, "OPT/WEBHOOK-");
    for (id, name) in WH_CHECKS {
        if id != "OPT/WEBHOOK-METHOD" {
            assert_eq!(r.tag(id), "FAIL", "{id} should fail against a receiver that refuses every delivery: {}", r.dump());
        }
        let entries = wh_entries(&log);
        assert_torn_down(&entries, name, id);
    }
}

#[test]
fn webhook_checks_delete_the_verb_and_the_secret_after_a_passing_check() {
    let (srv, log) = webhook_stub(WhMode::Verify);
    let r = webhook_run(&srv, "OPT/WEBHOOK-");
    assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "PASS", "{}", r.dump());
    assert_eq!(r.tag("OPT/WEBHOOK-GITHUB"), "PASS", "the verifying receiver should pass the github check: {}", r.dump());
    let entries = wh_entries(&log);
    assert_torn_down(&entries, "confwhmethod", "OPT/WEBHOOK-METHOD");
    assert_torn_down(&entries, "confwh-github", "OPT/WEBHOOK-GITHUB");
}

#[test]
fn webhook_checks_delete_the_secret_when_the_deploy_is_refused() {
    let (srv, log) = webhook_stub(WhMode::DeployRefused);
    let r = webhook_run(&srv, "OPT/WEBHOOK-");
    for (id, name) in WH_CHECKS {
        assert_ne!(r.tag(id), "PASS", "{id}: {}", r.dump());
        let entries = wh_entries(&log);
        let put = wh_pos(&entries, "PUT", &format!("/v1/confsecrets/{name}")).unwrap_or_else(|| panic!("{id}: no secret write"));
        assert!(
            wh_pos(&entries, "DELETE", &format!("/v1/confsecrets/{name}")).is_some_and(|i| i > put),
            "{id}: the secret {name} written before the refused deploy was left in the mount"
        );
    }
}

#[test]
fn webhook_check_that_passed_fails_when_its_teardown_fails_and_names_the_teardown() {
    let (srv, log) = webhook_stub(WhMode::VerbDeleteFails);
    let r = webhook_run(&srv, "OPT/WEBHOOK-METHOD");
    let (verb, secret) = assert_torn_down(&wh_entries(&log), "confwhmethod", "OPT/WEBHOOK-METHOD");
    assert!(secret > verb, "the secret delete must follow the failed verb delete");
    assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "FAIL", "a leftover public receiver must not pass: {}", r.dump());
    let d = r.detail("OPT/WEBHOOK-METHOD").to_ascii_lowercase();
    assert!(d.contains("teardown") || d.contains("delet") || d.contains("clean"), "the failure does not name the teardown: {d}");
}

#[test]
fn webhook_teardown_failure_does_not_mask_the_checks_own_failure() {
    let (srv, log) = webhook_stub(WhMode::VerbDeleteFails);
    let r = webhook_run(&srv, "OPT/WEBHOOK-GITHUB");
    let (verb, secret) = assert_torn_down(&wh_entries(&log), "confwh-github", "OPT/WEBHOOK-GITHUB");
    assert!(secret > verb, "the secret delete must follow the failed verb delete");
    assert_eq!(r.tag("OPT/WEBHOOK-GITHUB"), "FAIL", "{}", r.dump());
    assert!(r.detail("OPT/WEBHOOK-GITHUB").contains("a signature made with another key"), "the check's own verdict was masked: {}", r.dump());
}

// ---- OPT/WSCOPE-PATCH accessor deploy ------------------------------------------------------------

/// What the stub saw of the PATCH cell: the paths PATCHed, the verbs deployed, and the stored objects.
#[derive(Default)]
struct PatchState {
    patches: Vec<String>,
    deploys: Vec<String>,
    objects: std::collections::HashMap<String, String>,
}

/// A server that runs JavaScript and advertises write scope; `dispatches_accessors` adds the
/// `bare-path-accessor-dispatch` token and `accessor_verbs` the `active-properties` token. `accessor_status` is the status of the `:update` accessor deploy (a refusal
/// is 400 invalid-input as restact-js answers, other deploys always land). The stub reads the scope from the order of
/// the PATCHes on `wspatch/o1`: the first is outside the scope (403, object untouched), the next is inside it.
fn patch_server(dispatches_accessors: bool, accessor_verbs: bool, accessor_status: u16) -> (stub::Stub, Arc<Mutex<PatchState>>) {
    let state = Arc::new(Mutex::new(PatchState::default()));
    let s = state.clone();
    let mut doc = discovery_doc(json!([]));
    let mut features = vec!["source-languages", "invocation-write-scope"];
    if dispatches_accessors {
        features.push("bare-path-accessor-dispatch");
    }
    if accessor_verbs {
        features.push("active-properties");
    }
    doc["service"]["features"] = json!(features);
    doc["service"]["acceptedSourceLanguages"] = json!(["text/javascript"]);
    let srv = serve(move |req: &Req| {
        let path = stub::percent_decode(req.path());
        let mut st = s.lock().unwrap();
        match (req.method.as_str(), path.as_str()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/v1/modules") => {
                let verb = req.query("verb").unwrap_or_default();
                st.deploys.push(verb.clone());
                match (verb.ends_with(":update"), accessor_status) {
                    (true, 400) => Reply::json(400, json!({"title": "reserved name", "restact_code": "invalid-input"})),
                    (true, code) => Reply::json(code, json!({})),
                    (false, _) => Reply::json(201, json!({})),
                }
            }
            ("PUT", p) if p.starts_with("/v1/wspatch/") => {
                st.objects.insert(p.to_string(), String::from_utf8_lossy(&req.body).into_owned());
                Reply::json(201, json!({}))
            }
            ("GET", p) if p.starts_with("/v1/wspatch/") => match st.objects.get(p) {
                Some(b) => Reply::json(200, serde_json::from_str(b).unwrap_or(json!({}))),
                None => Reply::json(404, json!({"title": "not found"})),
            },
            ("DELETE", p) if p.starts_with("/v1/wspatch/") => match st.objects.remove(p) {
                Some(_) => Reply::empty(204),
                None => Reply::json(404, json!({"title": "not found"})),
            },
            ("PATCH", p) if p.starts_with("/v1/wspatch/") => {
                st.patches.push(p.to_string());
                let on_o1 = st.patches.iter().filter(|q| q.ends_with("/o1")).count();
                if p.ends_with("/o1") && on_o1 == 1 {
                    Reply::json(403, json!({"title": "forbidden", "restact_code": "forbidden"}))
                } else {
                    if p.ends_with("/o1") {
                        st.objects.insert(p.to_string(), r#"{"seed":"1","k":"v1"}"#.to_string());
                    }
                    Reply::json(200, json!({}))
                }
            }
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    });
    (srv, state)
}

fn patch_cell_env(dir: &std::path::Path) -> Vec<(&'static str, String)> {
    let mut env = with_all_fixtures(dir);
    env.push(("RESTACT_TOKEN_ALICE", "alice-token".to_string()));
    env.push(("RESTACT_TOKEN_BOB", "bob-token".to_string()));
    env.push(("RESTACT_CONFORMANCE_ONLY", "OPT/WSCOPE-PATCH".to_string()));
    env
}

fn updates_deployed(state: &Arc<Mutex<PatchState>>) -> usize {
    state.lock().unwrap().deploys.iter().filter(|v| v.ends_with(":update")).count()
}

#[test]
fn wscope_patch_skips_without_the_accessor_dispatch_token() {
    let dir = tempfile::tempdir().unwrap();
    let env = patch_cell_env(dir.path());
    let (srv, state) = patch_server(false, true, 400);
    let r = run_conformance(&srv.base, &as_env(&env));
    assert_eq!(r.tag("OPT/WSCOPE-PATCH"), "SKIP", "{}", r.dump());
    assert!(r.detail("OPT/WSCOPE-PATCH").contains("bare-path-accessor-dispatch"), "{}", r.dump());
    assert_eq!(updates_deployed(&state), 0, "no accessor deploy without the token\n{}", r.dump());
    assert!(state.lock().unwrap().patches.is_empty(), "no PATCH without the token\n{}", r.dump());
}

#[test]
fn wscope_patch_skips_without_the_active_properties_token() {
    let dir = tempfile::tempdir().unwrap();
    let env = patch_cell_env(dir.path());
    let (srv, state) = patch_server(true, false, 200);
    let r = run_conformance(&srv.base, &as_env(&env));
    assert_eq!(r.tag("OPT/WSCOPE-PATCH"), "SKIP", "{}", r.dump());
    assert!(r.detail("OPT/WSCOPE-PATCH").contains("active-properties"), "{}", r.dump());
    assert_eq!(updates_deployed(&state), 0, "no accessor deploy without the token\n{}", r.dump());
    assert!(state.lock().unwrap().patches.is_empty(), "no PATCH without the token\n{}", r.dump());
}

#[test]
fn wscope_patch_fails_when_an_advertising_server_refuses_the_accessor_deploy() {
    let dir = tempfile::tempdir().unwrap();
    let env = patch_cell_env(dir.path());
    let (srv, state) = patch_server(true, true, 400);
    let r = run_conformance(&srv.base, &as_env(&env));
    assert_eq!(r.tag("OPT/WSCOPE-PATCH"), "FAIL", "{}", r.dump());
    assert_eq!(updates_deployed(&state), 1, "the refused deploy must have been attempted\n{}", r.dump());
}

#[test]
fn wscope_patch_passes_when_the_accessor_deploy_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let env = patch_cell_env(dir.path());
    let (srv, state) = patch_server(true, true, 200);
    let r = run_conformance(&srv.base, &as_env(&env));
    assert_eq!(r.tag("OPT/WSCOPE-PATCH"), "PASS", "{}", r.dump());
    assert_eq!(updates_deployed(&state), 1, "{}", r.dump());
    assert_eq!(state.lock().unwrap().patches.len(), 3, "the control and both scoped PATCHes must reach the stub\n{}", r.dump());
}

// ---- write-scope cells skip without the features they use (restactd#1936) -------------------------

/// Advertises the write scope plus `extra`. Deploys answer `201`, a `/props` read answers `props`, anything else `404`.
fn wscope_server(extra: &[&str], props: u16) -> stub::Stub {
    let mut features = vec!["invocation-write-scope"];
    features.extend_from_slice(extra);
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(features);
    serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/v1/modules") => Reply::json(201, json!({})),
        ("GET", p) if p.ends_with("/props") => Reply::json(props, json!({})),
        _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
    })
}

fn wscope_run(srv: &stub::Stub, only: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let mut fixtures = with_all_fixtures(dir.path());
    fixtures.push(("RESTACT_FIX_OBJPROBE", dummy_fixture(dir.path(), "objprobe.wasm")));
    fixtures.push(("RESTACT_FIX_BYTES", dummy_fixture(dir.path(), "bytes.wasm")));
    let mut env = as_env(&fixtures);
    env.push(("RESTACT_TOKEN_ALICE", "alice-tok"));
    env.push(("RESTACT_TOKEN_BOB", "bob-tok"));
    env.push(("RESTACT_CONFORMANCE_ONLY", only));
    run_conformance(&srv.base, &env)
}

#[test]
fn wscope_set_bytes_cells_skip_without_object_binary_write() {
    let srv = wscope_server(&[], 404);
    let r = wscope_run(&srv, "OPT/WSCOPE-SETBYTES");
    for id in ["OPT/WSCOPE-SETBYTES", "OPT/WSCOPE-SETBYTESAT"] {
        assert_eq!(r.tag(id), "SKIP", "{id}\n{}", r.dump());
        assert!(r.detail(id).contains("object-binary-write"), "{id}: {}\n{}", r.detail(id), r.dump());
    }
}

#[test]
fn wscope_shared_skips_without_data_properties() {
    let srv = wscope_server(&[], 404);
    let r = wscope_run(&srv, "OPT/WSCOPE-SHARED");
    assert_eq!(r.tag("OPT/WSCOPE-SHARED"), "SKIP", "{}", r.dump());
    assert!(r.detail("OPT/WSCOPE-SHARED").contains("data-properties"), "{}", r.dump());
}

/// As `OPT/DATAPLANE-04` does: a server that declares data properties in its own configuration need not expose
/// `props`, so the cell that declares through it does not apply.
#[test]
fn wscope_shared_skips_when_props_is_not_exposed() {
    let srv = wscope_server(&["data-properties"], 404);
    let r = wscope_run(&srv, "OPT/WSCOPE-SHARED");
    assert_eq!(r.tag("OPT/WSCOPE-SHARED"), "SKIP", "{}", r.dump());
    assert!(r.detail("OPT/WSCOPE-SHARED").contains("props"), "{}", r.dump());
}

/// The fixture also reads bytes, so the set-bytes cells skip without `object-binary` too.
#[test]
fn wscope_set_bytes_cells_skip_without_object_binary() {
    let srv = wscope_server(&["object-binary-write"], 404);
    let r = wscope_run(&srv, "OPT/WSCOPE-SETBYTES");
    for id in ["OPT/WSCOPE-SETBYTES", "OPT/WSCOPE-SETBYTESAT"] {
        assert_eq!(r.tag(id), "SKIP", "{id}\n{}", r.dump());
        assert!(r.detail(id).contains("object-binary"), "{id}: {}\n{}", r.detail(id), r.dump());
    }
}

/// The gates name tokens a server advertises: with them the cells run (and fail here, on the stub's `404` seed).
#[test]
fn wscope_gated_cells_run_when_their_features_are_advertised() {
    let srv = wscope_server(&["object-binary-write", "object-binary", "data-properties"], 200);
    for (only, ids) in [
        ("OPT/WSCOPE-SETBYTES", &["OPT/WSCOPE-SETBYTES", "OPT/WSCOPE-SETBYTESAT"][..]),
        ("OPT/WSCOPE-SHARED", &["OPT/WSCOPE-SHARED"][..]),
    ] {
        let r = wscope_run(&srv, only);
        for id in ids {
            assert_eq!(r.tag(id), "FAIL", "{id}\n{}", r.dump());
        }
    }
}
