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

use crate::stub::{self, dummy_fixture, run_conformance, run_conformance_args, run_conformance_raw, serve, Reply, Req};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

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
        } else if req
            .path()
            .split('/')
            .any(|seg| matches!(stub::percent_decode(seg).split(':').next(), Some(".") | Some("..")))
            || (req.path().starts_with("/act/") && stub::percent_decode(req.path()).contains('\u{FFFD}'))
        {
            // A dot segment, or a path that is not UTF-8 once decoded, is a client error with a problem body.
            Reply {
                status: 400,
                content_type: "application/problem+json",
                body: json!({"title": "bad request", "restact_code": "invalid-input"}).to_string(),
                location: None,
                headers: Vec::new(),
            }
        } else if req.path() == "/act/nocolon" {
            Reply::json(400, json!({"title": "bad request"}))
        } else if req.path().starts_with("/act/") && req.path().contains(':') {
            Reply {
                status: 404,
                content_type: "application/problem+json",
                body: json!({"title": "not found", "restact_code": "not-found", "restact_verb": "x"}).to_string(),
                location: None,
                headers: Vec::new(),
            }
        } else {
            Reply::json(404, json!({"title": "not found", "restact_code": "not-found"}))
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

// ---- restact#362: CORE/DISC-03 ------------------------------------------------------------------

#[test]
fn disc_03_discovery_verbs_array_contract() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = with_all_fixtures(dir.path());
    let env = as_env(&fixtures);

    let mut no_verbs = discovery_doc(json!([]));
    no_verbs.as_object_mut().unwrap().remove("verbs");

    let cases: &[(&str, Value, &str)] = &[
        ("empty verbs[] passes", discovery_doc(json!([])), "PASS"),
        ("missing verbs array fails", no_verbs, "FAIL"),
        ("missing route fails", discovery_doc(json!([{"verb": {"name": "b", "kind": "function"}}])), "FAIL"),
        ("missing verb fails", discovery_doc(json!([{"route": "a:b"}])), "FAIL"),
        ("missing verb.name fails", discovery_doc(json!([{"route": "a:b", "verb": {"kind": "function"}}])), "FAIL"),
        (
            "well-formed entry passes",
            discovery_doc(json!([{"route": "a:b", "verb": {"name": "b", "kind": "function"}}])),
            "PASS",
        ),
    ];
    for (label, doc, want) in cases {
        let srv = bare_server(doc.clone());
        let rep = run_conformance(&srv.base, &env);
        assert_eq!(rep.tag("CORE/DISC-03"), *want, "{label}: {}", rep.dump());
    }
}

// ---- restact#241: missing/unreadable fixtures ---------------------------------------------------

/// With the wasm fixtures unavailable, a check that needs the `conf:*` verbs setup would have
/// deployed SKIPs; none FAILs.
fn assert_no_fail(rep: &stub::Report) {
    let failed: Vec<String> = rep.verdicts.iter().filter(|(_, (t, _))| t == "FAIL").map(|(id, _)| id.clone()).collect();
    assert!(
        failed.is_empty(),
        "checks that cannot run without the fixtures must SKIP, not FAIL: {failed:?}\n{}",
        rep.dump()
    );
}

#[test]
fn missing_and_unreadable_fixtures_skip_without_blocking_other_checks() {
    // Unset fixtures skip dependent checks without exiting 2, while fixture-free checks pass.
    let srv = bare_server(discovery_doc(json!([])));
    // No fixture env at all, and setup NOT disabled: a server without the wasm tier.
    let rep = run_conformance(&srv.base, &[]);
    assert_ne!(rep.code, Some(2), "a missing fixture must not abort the run: {}", rep.dump());
    assert_eq!(rep.tag("CORE/METH-05"), "SKIP", "a check that needs the demo fixture reports SKIP: {}", rep.dump());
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

    // Unreadable fixture path skips dependent checks without exiting 2.
    let missing = "/nonexistent/restact-conformance/demo.wasm";
    let rep = run_conformance(
        &srv.base,
        &[("RESTACT_FIX_DEMO", missing), ("RESTACT_FIX_WC", missing), ("RESTACT_FIX_NET", missing)],
    );
    assert_ne!(rep.code, Some(2), "an unreadable fixture must not abort the run: {}", rep.dump());
    assert_eq!(rep.tag("CORE/METH-05"), "SKIP", "{}", rep.dump());
    assert_eq!(rep.tag("CORE/DISC-01"), "PASS", "{}", rep.dump());
    assert_no_fail(&rep);

    // Self-deploying check still runs when DEMO is set and setup is skipped (WC unset).
    // DEMO set, WC unset: setup is skipped, but a check that deploys its own `conf:*` verb from the
    // DEMO fixture still runs (it is not blocked behind the skipped setup).
    let dir = tempfile::tempdir().unwrap();
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(["verb-private-default"]);
    let srv_self = serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/act/modules") => Reply::json(201, json!({})),
        ("PUT", p) if p.ends_with("/policy") => Reply::empty(204),
        _ => Reply::json(404, json!({"title": "not found"})),
    });
    let demo = dummy_fixture(dir.path(), "demo.wasm");
    let rep = run_conformance(
        &srv_self.base,
        &[("RESTACT_FIX_DEMO", demo.as_str()), ("RESTACT_TOKEN_ALICE", "a"), ("RESTACT_TOKEN_BOB", "b")],
    );
    assert_ne!(rep.tag("AUTHZ/KEEP-ON-REPLACE"), "SKIP", "it deploys conf:keep itself: {}", rep.dump());
    assert_ne!(rep.tag("AUTHZ/BORN-PRIVATE"), "SKIP", "it deploys conf:born itself: {}", rep.dump());
}

// ---- restact#240: OPT/VERB-DESCRIPTION ----------------------------------------------------------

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
            ("POST", "/act/modules") => {
                let route = req.query("verb").unwrap_or_default();
                let desc = req.query("description").filter(|d| !d.is_empty());
                verbs.retain(|(r, _)| *r != route);
                verbs.push((route, desc));
                Reply::empty(201)
            }
            ("PUT", p) if p.ends_with("/code") => {
                let route = p.trim_start_matches("/act/").trim_end_matches("/code").to_string();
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

#[test]
fn verb_description_check_matrix() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = with_all_fixtures(dir.path());
    let env = as_env(&fixtures);
    for (mode, want) in [
        (Mode::Faithful, "PASS"),
        (Mode::Omits, "SKIP"),
        (Mode::EscapesMarkup, "FAIL"),
        (Mode::FoldsPlus, "FAIL"),
        (Mode::FlattensNewline, "FAIL"),
        (Mode::DropsMultibyte, "FAIL"),
        (Mode::LosesItOnCodePut, "FAIL"),
    ] {
        let srv = description_server(mode);
        let rep = run_conformance(&srv.base, &env);
        assert_eq!(rep.tag("OPT/VERB-DESCRIPTION"), want, "{mode:?}: {}", rep.dump());
    }
}

// ---- restact#808: OPT/VERB-SCHEMAS-01 -----------------------------------------------------------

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
            ("POST", "/act/modules") => {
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
                let route = p.trim_start_matches("/act/").trim_end_matches("/meta");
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
                let route = p.trim_start_matches("/act/").trim_end_matches("/code").to_string();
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

#[test]
fn verb_schemas_check_matrix() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = with_all_fixtures(dir.path());
    let env = as_env(&fixtures);
    for (mode, want) in [
        (SchemaMode::Faithful, "PASS"),
        (SchemaMode::NullAfterClear, "FAIL"),
        (SchemaMode::EmptyAfterClear, "FAIL"),
        (SchemaMode::LosesItOnCodePut, "FAIL"),
    ] {
        let srv = schema_server(mode);
        let rep = run_conformance(&srv.base, &env);
        assert_eq!(rep.tag("OPT/VERB-SCHEMAS-01"), want, "{mode:?}: {}", rep.dump());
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
    for k in
        ["RESTACT_FIX_DEMO", "RESTACT_FIX_WC", "RESTACT_FIX_NET", "RESTACT_FIX_COUNTER", "RESTACT_CONFORMANCE_NO_SETUP"]
    {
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
fn t7_installed_fixtures_discovery_override_and_fallback() {
    let srv = bare_server(discovery_doc(json!([])));

    // Installed fixtures found when env unset.
    {
        let root = tempfile::tempdir().unwrap();
        fixture_tree(root.path());
        let rep = run_installed(&srv.base, root.path(), &[]);
        assert!(!rep.stderr.contains("fixture path env RESTACT_FIX_DEMO is not set"), "{}", rep.dump());
        assert!(!rep.stderr.contains("skipping fixture setup"), "{}", rep.dump());
    }

    // Explicit env wins over installed fixture (even when broken).
    {
        let root = tempfile::tempdir().unwrap();
        fixture_tree(root.path());
        let missing = root.path().join("nope.wasm");
        let rep = run_installed(&srv.base, root.path(), &[("RESTACT_FIX_DEMO", missing.to_str().unwrap())]);
        assert!(rep.stderr.contains("RESTACT_FIX_DEMO") && rep.stderr.contains("unreadable"), "{}", rep.dump());
    }

    // Without env or installed fixtures, checks skip without exiting 2.
    {
        let root = tempfile::tempdir().unwrap();
        let rep = run_installed(&srv.base, root.path(), &[]);
        assert_ne!(rep.code, Some(2), "{}", rep.dump());
        assert_eq!(rep.tag("CORE/METH-05"), "SKIP", "{}", rep.dump());
    }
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
    // Accepts every module deploy and every policy write, like a host that stores the verb.
    let srv = serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/act/modules") => {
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
    for k in [
        "RESTACT_FIX_OBJPROBE",
        "RESTACT_FIX_OBJPROBE_EVENT",
        "RESTACT_FIX_BYTES",
        "RESTACT_FIX_HTTP",
        "RESTACT_FIX_DEMO",
        "RESTACT_FIX_WC",
        "RESTACT_FIX_NET",
        "RESTACT_FIX_COUNTER",
        "RESTACT_CONFORMANCE_NO_SETUP",
    ] {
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
    assert!(
        rep.verdicts.keys().any(|id| id.starts_with("OPT/WSCOPE-")),
        "the intercept did not fire: no write-scope cell ran\n{}",
        rep.dump()
    );
    let body_of = |verb: &str| {
        deploys.lock().unwrap().iter().find(|(v, _)| v == verb).map(|(_, b)| String::from_utf8_lossy(b).into_owned())
    };
    assert_eq!(
        body_of("wsrow:act").as_deref(),
        Some("\0asm-obj_probe_wscope_sdk.wasm"),
        "the rows cell must deploy the base probe\n{}",
        rep.dump()
    );
    assert_eq!(
        body_of("wspub:act").as_deref(),
        Some("\0asm-obj_probe_sdk.wasm"),
        "the publish cell must deploy the event probe\n{}",
        rep.dump()
    );
    for var in ["RESTACT_FIX_OBJPROBE_EVENT", "RESTACT_FIX_OBJPROBE", "RESTACT_FIX_BYTES"] {
        let needle = format!("fixture path env {var} is not set");
        assert!(
            !rep.stderr.contains(&needle) && !rep.stdout.contains(&needle),
            "{var} was not found beside the binary\n{}",
            rep.dump()
        );
    }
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
        if req.path() == "/act/nocolon" {
            std::thread::sleep(std::time::Duration::from_millis(400));
            return Reply::json(400, json!({"title": "bad request"}));
        }
        match req.path() {
            "/.well-known/restact" => Reply::json(200, doc.clone()),
            p if p.starts_with("/act/") && p.contains(':') => Reply {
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
    rep.stdout
        .lines()
        .filter(|l| ["  PASS ", "  FAIL ", "  SKIP ", "  WARN "].iter().any(|p| l.starts_with(p)))
        .collect()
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

#[test]
fn timing_default_format_opt_in_elapsed_footer_and_summary_invariance() {
    let dir = tempfile::tempdir().unwrap();
    let srv = slow_addr_server();
    let env = with_all_fixtures(dir.path());
    let plain = run_conformance(&srv.base, &as_env(&env));
    let mut timed_env = as_env(&env);
    timed_env.push(("RESTACT_CONFORMANCE_TIMING", "1"));
    let timed = run_conformance(&srv.base, &timed_env);

    // Default output has no timing text and pins the line/summary format.
    assert!(!plain.stdout.contains(" ms]") && !plain.stdout.to_lowercase().contains("slowest"), "{}", plain.dump());
    assert!(!plain.stderr.to_lowercase().contains("slowest"), "{}", plain.dump());
    let pl = verdict_lines(&plain);
    // PASS: tag, id padded to 13, draft padded to 22, nothing after.
    let pass = pl.iter().find(|l| l.starts_with("  PASS CORE/ADDR-01")).copied().unwrap_or("MISSING");
    assert_eq!(pass, format!("  PASS {:<13} {:<22}", "CORE/ADDR-01", "core §Addressing"), "{}", plain.dump());
    // FAIL: ` — <reason>` after the padded draft (the stub has no verbs array to match here).
    let fail = pl.iter().find(|l| l.starts_with("  FAIL ")).copied().expect("the stub fails at least one check");
    let (head, reason) = fail.split_once(" — ").expect("a FAIL line carries ` — reason`");
    assert!(head.len() >= "  FAIL ".len() + 13 + 1 + 22 && !reason.is_empty(), "{fail:?}");
    // SKIP: ` (<reason>)` after the padded draft.
    let skip = pl.iter().find(|l| l.starts_with("  SKIP AUTHZ/CASCADE-FAILCLOSED")).copied().unwrap_or("MISSING");
    assert_eq!(
        skip,
        format!(
            "  SKIP {:<13} {:<22} (no auth tokens (set RESTACT_TOKEN_ALICE/BOB))",
            "AUTHZ/CASCADE-FAILCLOSED", "objects §Object Binding"
        ),
        "{}",
        plain.dump()
    );
    // The summary is the exact shape consumers see.
    let sum = summary_line(&plain);
    let shape = ["passed", "failed", "warned", "skipped"];
    let words: Vec<&str> = sum.split(", ").collect();
    let ok = words.len() == 4
        && words.iter().zip(shape).all(|(w, name)| {
            w.strip_suffix(name)
                .and_then(|n| n.strip_suffix(' '))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
    assert!(
        ok,
        "summary must match `^\\d+ passed, \\d+ failed, \\d+ warned, \\d+ skipped$`: {sum:?}\n{}",
        plain.dump()
    );

    // Opt-in appends elapsed to every check line.
    let tl = verdict_lines(&timed);
    assert_eq!(pl.len(), tl.len(), "same checks run: {}", timed.dump());
    assert!(!tl.is_empty());
    for (p, t) in pl.iter().zip(tl.iter()) {
        let ms = trailing_ms(t).unwrap_or_else(|| panic!("no trailing ` [N ms]` on {t:?}\n{}", timed.dump()));
        let stem = t.strip_suffix(&format!(" [{ms} ms]")).unwrap();
        assert_eq!(stem, *p, "the timed line is the default line plus the suffix");
    }
    let addr = tl.iter().find(|l| l.contains("CORE/ADDR-01")).unwrap();
    assert!(trailing_ms(addr).unwrap() >= 400, "CORE/ADDR-01 waited 400 ms on the stub: {addr:?}");

    // Slowest-10 footer follows summary line, sorted slowest first with CORE/ADDR-01 at the top.
    let lines: Vec<&str> = timed.stdout.lines().collect();
    let sum_pos = lines.iter().position(|l| l.contains(" passed, ") && l.ends_with(" skipped")).expect("summary line");
    let hdr = lines
        .iter()
        .position(|l| *l == "slowest 10 checks:")
        .unwrap_or_else(|| panic!("no `slowest 10 checks:` footer\n{}", timed.dump()));
    assert!(hdr > sum_pos, "the footer follows the summary line");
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

    // Exit code and summary counts are unchanged.
    assert_eq!(plain.code, timed.code, "{}", timed.dump());
    assert_ne!(sum, "", "{}", plain.dump());
    assert_eq!(sum, summary_line(&timed));
}

// ---- RD2: `--profile core` & labels (restactd#811, Refs restact#40) --------------------------

#[test]
fn profile_core_default_labels_missing_token_and_unknown_profile() {
    // Without the flag every check runs, each gated on discovery as before: the extension checks
    // are listed (as SKIP, their token not advertised). This anchors the profile test below: the
    // ids it expects to be absent are present here, so the profile test cannot pass vacuously.
    // #811: the core requires `query-input`. A server whose discovery omits it fails the core profile
    // (the token is reported missing and its checks run instead of skipping); the default run still
    // skips those checks and reports no token failure.
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let fixtures = with_all_fixtures(dir.path());
    let env = as_env(&fixtures);

    // Default run lists extension checks as skips, labels defining documents, and omits token failure.
    let default = run_conformance(&srv.base, &env);
    for id in ["OPT/EVENT-PUBLISH", "OPT/OBJLIST-01", "CORE/DISC-03"] {
        assert!(default.verdicts.contains_key(id), "the default run must list {id}: {}", default.dump());
    }
    assert_eq!(default.tag("OPT/EVENT-PUBLISH"), "SKIP", "{}", default.dump());
    let line = |id: &str| {
        default.stdout.lines().find(|l| l.split_whitespace().nth(1) == Some(id)).map(str::to_string).unwrap_or_default()
    };
    assert!(line("CORE/DISC-03").contains(" core §Discovery"), "{}", default.dump());
    assert!(line("OPT/OBJLIST-01").contains(" objects §Object collection listing"), "{}", default.dump());
    assert!(line("OPT/EVENT-PUBLISH").contains(" events §"), "{}", default.dump());
    // The `?input=` checks are core rules, so they run whatever the server advertises.
    assert_ne!(default.tag("CORE/QINPUT-01"), "SKIP", "the ?input= checks are not gated: {}", default.dump());
    assert_eq!(default.tag("CORE-TOKEN/query-input"), "MISSING", "{}", default.dump());
    assert!(!default.stdout.lines().any(|l| l.contains("FAIL") && l.contains("query-input")), "{}", default.dump());

    // `--profile core` runs only core checks, labels core, and fails missing core token.
    let core = run_conformance_args(&srv.base, &env, &["--profile", "core"]);
    assert_eq!(core.tag("CORE/DISC-03"), "PASS", "{}", core.dump());
    assert!(core.verdicts.len() >= 10, "{}", core.dump());
    // The intercept fired: the same ids are listed by the default run (see above).
    for id in ["OPT/EVENT-PUBLISH", "OPT/OBJLIST-01"] {
        assert!(!core.verdicts.contains_key(id), "{id} must not be listed under --profile core: {}", core.dump());
    }
    for l in
        core.stdout.lines().filter(|l| matches!(l.split_whitespace().next(), Some("PASS" | "FAIL" | "SKIP" | "WARN")))
    {
        // Every printed label names the core as the defining document.
        assert!(l.contains(" core §"), "a result line outside the core: {l}");
    }
    assert_eq!(core.tag("CORE-TOKEN/query-input"), "FAIL", "{}", core.dump());
    assert!(core.stdout.lines().any(|l| l.contains("FAIL") && l.contains("query-input")), "{}", core.dump());
    assert_eq!(core.code, Some(1), "{}", core.dump());

    // Unknown profile exits 2 before contacting the server.
    // A dead base URL: if the runner tried discovery first it would still exit 2, but its stderr
    // would say it could not reach the server, not that the profile is unknown.
    let bad = run_conformance_args("http://127.0.0.1:1", &[], &["--profile", "nonsense"]);
    assert_eq!(bad.code, Some(2), "{}", bad.dump());
    assert!(bad.stderr.contains("nonsense"), "{}", bad.stderr);
    assert!(!bad.stderr.contains("cannot reach"), "{}", bad.stderr);
}

// ---- base URL with a path prefix ----------------------------------------------------------------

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
            ("POST", "/restact/act/conf:run") => {
                Reply::located(202, "/restact/operations/1", json!({"name": "operations/1", "done": false}))
            }
            ("GET", "/restact/operations/1") => Reply::json(200, json!({"done": true, "output": "polled"})),
            ("DELETE", "/restact/operations/1") => Reply::json(200, json!({})),
            ("GET", "/restact/openapi.json") => {
                Reply::json(200, json!({"openapi": "3.1.0", "info": {"x-restact": {}}, "paths": {}}))
            }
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
        assert!(
            target.starts_with("/restact/") && !target.starts_with("/restact/restact"),
            "request left or doubled the prefix: {t}"
        );
    }
}

// ---- #1447: text off-terminal & `--format json` -------------------------------------------------

#[test]
fn output_formatting_no_colour_on_pipe_and_json_matches_text() {
    // Text output to a pipe carries no ANSI escapes, so a harness can read the table as written.
    // `--format json` prints one JSON object per check and nothing else on stdout; each object agrees
    // with the text run's verdict, and the exit code is the same.
    let dir = tempfile::tempdir().unwrap();
    let srv = bare_server(discovery_doc(json!([])));
    let env = with_all_fixtures(dir.path());

    let raw = run_conformance_raw(&srv.base, &as_env(&env), &[]);
    let raw_stdout = String::from_utf8_lossy(&raw.stdout);
    assert!(raw_stdout.contains("  PASS CORE/DISC-03 "), "{raw_stdout}");
    assert!(!raw_stdout.contains('\u{1b}'), "stdout is a pipe, so no colour escapes: {raw_stdout:?}");
    let text = stub::report_from(raw);

    // Timing is on so a footer leaking into the JSON stream would fail the parse below.
    let mut json_env = as_env(&env);
    json_env.push(("RESTACT_CONFORMANCE_TIMING", "1"));
    let out = run_conformance_raw(&srv.base, &json_env, &["--format", "json"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut seen = std::collections::HashMap::new();
    for line in stdout.lines() {
        let v: Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("not a JSON line ({e}): {line:?}\n{stdout}"));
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

// ---- OPT/JS-COMPOSE-DENY & OPT/PY-COMPOSE-DENY --------------------------------------------------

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
        "/act/modules" => Reply::json(201, json!({})),
        "/act/jsx-nc:go" | "/act/pyx-nc:go" if composition => {
            Reply::json(403, json!({"title": "forbidden", "restact_code": "not-declared"}))
        }
        "/act/jsx-nc:go" | "/act/pyx-nc:go" => {
            Reply::json(501, json!({"title": "unsupported", "restact_code": "unsupported-feature"}))
        }
        _ => Reply::json(404, json!({"title": "not found"})),
    })
}

#[test]
fn script_compose_deny_gating() {
    let dir = tempfile::tempdir().unwrap();
    let env = with_all_fixtures(dir.path());
    for (composition, want_tag) in [(false, "SKIP"), (true, "PASS")] {
        let srv = script_compose_server(composition);
        let r = run_conformance(&srv.base, &as_env(&env));
        for id in ["OPT/JS-COMPOSE-DENY", "OPT/PY-COMPOSE-DENY"] {
            assert_eq!(r.tag(id), want_tag, "composition={composition} {id}\n{}", r.dump());
            if !composition {
                assert!(r.detail(id).contains("composition"), "{id}\n{}", r.dump());
            }
        }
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
    compose_run_with(srv, only, &[])
}

/// `compose_run` with further variables.
fn compose_run_with(srv: &stub::Stub, only: &str, extra: &[(&'static str, &str)]) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let mut fixtures = with_all_fixtures(dir.path());
    fixtures.push(("RESTACT_FIX_COUNTER", dummy_fixture(dir.path(), "counter.js")));
    let mut env = as_env(&fixtures);
    env.push(("RESTACT_TOKEN_ALICE", "alice-tok"));
    env.push(("RESTACT_TOKEN_BOB", "bob-tok"));
    env.push(("RESTACT_CONFORMANCE_ONLY", only));
    env.extend_from_slice(extra);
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
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("POST", "/act/jschain:outer" | "/act/pychain:outer")
                if req.header("authorization") == Some("Bearer bob-tok") =>
            {
                Reply::json(403, json!({"title": "forbidden", "restact_code": "forbidden"}))
            }
            ("POST", "/act/jschain:outer" | "/act/pychain:outer") => Reply::json(200, json!("inner")),
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

/// (check id, a request the check makes once it has started composing, a request every run of it makes).
const WHOLE_GATED: [(&str, &str, &str); 4] = [
    ("AUTHZ/JS-COMPOSE-CALLER", "jschain:", "verb=jschain:inner"),
    ("AUTHZ/PY-COMPOSE-CALLER", "pychain:", "verb=pychain:inner"),
    ("AUTHZ/READERS-COMPOSE", "rdchain:", "confrdc/ws"),
    ("AUTHZ/DELEG-BOUND-NOT-FORGEABLE", "dgbf:", "/act/tokens/grants"),
];

#[test]
fn whole_gated_composition_checks_skip_without_composition() {
    for &(id, composing, _) in &WHOLE_GATED {
        let seen: Seen = Arc::default();
        let srv = chain_server(false, seen.clone());
        let r = compose_run(&srv, id);
        assert_eq!(r.tag(id), "SKIP", "{id}\n{}", r.dump());
        assert!(r.detail(id).contains("composition"), "{id}\n{}", r.dump());
        assert!(!seen_has(&seen, composing), "{id} composed anyway:\n{}", seen_dump(&seen));
    }
}

#[test]
fn whole_gated_composition_checks_run_with_composition() {
    for &(id, _, started) in &WHOLE_GATED {
        let seen: Seen = Arc::default();
        let srv = chain_server(true, seen.clone());
        let r = compose_run(&srv, id);
        assert_ne!(r.tag(id), "SKIP", "{id}\n{}", r.dump());
        assert!(seen_has(&seen, started), "{id} never reached the server:\n{}", seen_dump(&seen));
        if id.contains("COMPOSE-CALLER") {
            assert_eq!(r.tag(id), "PASS", "{id}\n{}", r.dump());
        }
    }
}

// ---- leg gates: DELEG-ACTOR(-PY) and IDENT/PAIRWISE(-PY) ----------------------------------------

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
            ("POST", "/act/modules") => {
                let verb = req.query("verb").unwrap_or_default();
                if req.query("calls").is_some() && !composition {
                    return Reply::json(501, json!({"title": "unsupported", "restact_code": "unsupported-feature"}));
                }
                let obj = verb.split(':').next().unwrap_or("").to_string();
                owners.lock().unwrap().insert(obj, caller.map(|c| c.0).unwrap_or("").to_string());
                Reply::json(201, json!({}))
            }
            ("PUT", _) => Reply::empty(204),
            ("POST", "/act/tokens/grants") => no_store(Reply::json(201, json!({"id": "g1"}))),
            ("POST", "/act/tokens/exchange") => Reply::json(200, json!({"access_token": "dtok"})),
            ("DELETE", p) if p.starts_with("/act/tokens/grants/") => no_store(Reply::empty(204)),
            ("POST", p) if p.starts_with("/act/") && p.contains(':') => {
                let (obj, verb) = p["/act/".len()..].split_once(':').unwrap_or_default();
                let Some(owner) = owners.lock().unwrap().get(obj).cloned() else {
                    return Reply::json(404, json!({"title": "not found"}));
                };
                let is_hop = verb == "hop" || (verb == "run" && obj.ends_with('h'));
                if is_hop && !composition {
                    return Reply::json(501, json!({"title": "unsupported", "restact_code": "unsupported-feature"}));
                }
                let subject = caller.map(|c| read(&owner, c.0));
                let actor =
                    caller.and_then(|c| c.1).map(|a| if real { a.to_string() } else { "delegated".to_string() });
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
                    _ => {
                        Reply::json(200, json!({"s": subject, "k": if real { "real" } else { "pairwise" }, "c": null}))
                    }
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

const LEGS: [Leg; 4] = [
    Leg { id: "AUTHZ/DELEG-ACTOR", lang: JS, real: true, non_hop: "/act/dgac", hop: "h:run" },
    Leg { id: "AUTHZ/DELEG-ACTOR-PY", lang: PY, real: true, non_hop: "/act/dgacpy", hop: "h:run" },
    Leg { id: "IDENT/PAIRWISE", lang: JS, real: false, non_hop: ":one", hop: ":hop" },
    Leg { id: "IDENT/PAIRWISE-PY", lang: PY, real: false, non_hop: ":one", hop: ":hop" },
];

/// An invocation, not a deploy: a deploy's `verb=` query names the same route.
fn posted(seen: &Seen, needle: &str) -> bool {
    seen.lock()
        .unwrap()
        .iter()
        .any(|l| l.starts_with("POST /act/") && !l.starts_with("POST /act/modules") && l.contains(needle))
}

#[test]
fn leg_gated_checks_skip_only_hop_without_composition() {
    for leg in &LEGS {
        let seen: Seen = Arc::default();
        let srv = identity_server(leg.real, false, &[leg.lang], seen.clone());
        let r = compose_run(&srv, leg.id);
        assert_eq!(r.tag(leg.id), "PASS", "{} must run without the hop\n{}\n{}", leg.id, r.dump(), seen_dump(&seen));
        assert!(posted(&seen, leg.non_hop), "{} never reached its non-hop legs:\n{}", leg.id, seen_dump(&seen));
        assert!(!seen_has(&seen, "calls="), "{} deployed a composing verb:\n{}", leg.id, seen_dump(&seen));
        assert!(!posted(&seen, leg.hop), "{} invoked the hop:\n{}", leg.id, seen_dump(&seen));
    }
}

#[test]
fn leg_gated_checks_run_hop_with_composition() {
    for leg in &LEGS {
        let seen: Seen = Arc::default();
        let srv = identity_server(leg.real, true, &[leg.lang], seen.clone());
        let r = compose_run(&srv, leg.id);
        assert_eq!(r.tag(leg.id), "PASS", "{}\n{}\n{}", leg.id, r.dump(), seen_dump(&seen));
        assert!(seen_has(&seen, "calls="), "{} never deployed the composing verb:\n{}", leg.id, seen_dump(&seen));
        assert!(posted(&seen, leg.hop), "{} never invoked the hop:\n{}", leg.id, seen_dump(&seen));
    }
}

// ---- webhook receivers: runs_as, random keys, narrow grants, teardown (restactd#1937) --------

/// Advertises HTTP verbs and webhook verification, with or without `runs-as-owner`. Without it, a
/// deploy naming `runs_as` is refused `400`, as the draft's unrecognized-parameter rule requires. A
/// deployed receiver answers a non-POST method `405` and every POST `403` `signature-invalid`
/// `missing-header`.
fn webhook_server(runs_as_owner: bool, deploys: Arc<Mutex<Vec<String>>>) -> stub::Stub {
    let mut features = vec!["verb-http-handler", "webhook-verification", "secrets-management"];
    if runs_as_owner {
        features.push("runs-as-owner");
    }
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(features);
    serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/act/modules") => {
            deploys.lock().unwrap().push(req.target.clone());
            if !runs_as_owner && req.target.contains("runs_as") {
                Reply::json(
                    400,
                    json!({"title": "bad request", "restact_code": "invalid-input", "detail": "unrecognized parameter runs_as"}),
                )
            } else {
                Reply::json(201, json!({}))
            }
        }
        ("PUT", p) if p.starts_with("/secrets/") => Reply::json(201, json!({"version": "1"})),
        ("POST", p) if p.ends_with(":recv") => Reply::json(
            403,
            json!({"title": "forbidden", "restact_code": "signature-invalid", "detail": "this route accepts only signed deliveries: missing-header"}),
        ),
        (_, p) if p.ends_with(":recv") => {
            Reply::json(405, json!({"title": "method not allowed"})).with_header("allow", "POST")
        }
        _ => Reply::json(404, json!({"title": "not found"})),
    })
}

fn webhook_run(srv: &stub::Stub, only: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let mut fixtures = with_all_fixtures(dir.path());
    fixtures.push(("RESTACT_FIX_HTTP", dummy_fixture(dir.path(), "http.wasm")));
    let mut env = as_env(&fixtures);
    env.push(("RESTACT_CONFORMANCE_WEBHOOK_OWNER", "alice"));
    env.push(("RESTACT_CONFORMANCE_ONLY", only));
    run_conformance(&srv.base, &env)
}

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
    doc["service"]["features"] =
        json!(["verb-http-handler", "webhook-verification", "secrets-management", "runs-as-owner"]);
    let refuse = |why: &str| {
        Reply::json(
            403,
            json!({"title": "forbidden", "restact_code": "signature-invalid", "detail": format!("this route accepts only signed deliveries: {why}")}),
        )
    };
    let srv = serve(move |req: &Req| {
        log2.lock().unwrap().push((req.method.clone(), req.target.clone(), req.body.clone()));
        if let Some(id) = req.header("webhook-id").filter(|i| !i.is_empty()) {
            log2.lock().unwrap().push(("HDR".into(), "webhook-id".into(), id.as_bytes().to_vec()));
        }
        let deleted = req.method == "DELETE";
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") if mode == WhMode::DeployRefused => {
                Reply::json(400, json!({"title": "bad request", "restact_code": "invalid-input", "detail": "refused"}))
            }
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("PUT", p) if p.starts_with("/secrets/") => {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
                assert_eq!(v["verifiers"][0]["owner"], "alice", "the key is not bound with an array: {v}");
                secrets.lock().unwrap().insert(wh_name(p).into(), v["value"].as_str().unwrap_or("").to_string());
                Reply::json(201, json!({"version": "1"}))
            }
            (_, p) if deleted && p.ends_with("/code") && mode == WhMode::VerbDeleteFails => {
                Reply::json(500, json!({"title": "boom"}))
            }
            (_, p) if deleted && (p.ends_with("/code") || p.starts_with("/secrets/")) => Reply::empty(204),
            ("POST", p) if p.ends_with(":recv") && mode == WhMode::Verify && p.contains("confwh-github") => {
                let Some(sig) = req.header("x-hub-signature-256") else { return refuse("missing-header") };
                let name = p.trim_start_matches("/act/").trim_end_matches(":recv");
                let key = secrets.lock().unwrap().get(name).cloned().unwrap_or_default();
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
                Reply {
                    content_type: "text/plain",
                    body: ops[0]["value"].as_str().unwrap_or("").to_string(),
                    ..Reply::empty(200)
                }
            }
            ("POST", p) if p.ends_with(":recv") => refuse("missing-header"),
            (_, p) if p.ends_with(":recv") => {
                Reply::json(405, json!({"title": "method not allowed"})).with_header("allow", "POST")
            }
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    });
    (srv, log)
}

/// The last segment of a secret's path; the folder above it is new in each check.
fn wh_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

/// The first request of `method` on the secret `name`.
fn wh_secret_pos(log: &[(String, String, Vec<u8>)], method: &str, name: &str) -> Option<usize> {
    log.iter().position(|(m, t, _)| m == method && t.starts_with("/secrets/confwh") && wh_name(t) == name)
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
        .filter(|(m, t, _)| m == "PUT" && t.starts_with("/secrets/"))
        .map(|(_, t, b)| {
            let v: Value = serde_json::from_slice(b).unwrap();
            (wh_name(t).to_string(), v["value"].as_str().unwrap().to_string())
        })
        .collect()
}

/// Asserts the verb and the secret were deleted after the check's last request to its receiver route, and
/// returns the positions of the verb delete and the secret delete.
fn assert_torn_down(log: &[(String, String, Vec<u8>)], route_name: &str, ctx: &str) -> (usize, usize) {
    let recv = format!("/act/{route_name}:recv");
    let last_delivery = log
        .iter()
        .rposition(|(_, t, _)| t.split('?').next() == Some(recv.as_str()))
        .unwrap_or_else(|| panic!("{ctx}: the check never sent a request to {recv}"));
    let del_secret = wh_secret_pos(log, "DELETE", route_name);
    let del_verb = wh_pos(log, "DELETE", &format!("{recv}/code"));
    let (Some(secret), Some(verb)) = (del_secret, del_verb) else {
        panic!("{ctx}: teardown incomplete for {route_name}: verb delete {del_verb:?}, secret delete {del_secret:?}")
    };
    assert!(secret > last_delivery, "{ctx}: the secret {route_name} was deleted before the check finished");
    assert!(verb > last_delivery, "{ctx}: the verb {route_name}:recv was deleted before the check finished");
    (verb, secret)
}

#[test]
fn webhook_deploy_parameters_runs_as_and_denied_grants() {
    for runs_as_owner in [false, true] {
        let deploys: Arc<Mutex<Vec<String>>> = Arc::default();
        let srv = webhook_server(runs_as_owner, deploys.clone());
        let r = webhook_run(&srv, "OPT/WEBHOOK-");
        assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "PASS", "runs_as_owner={runs_as_owner}: {}", r.dump());
        // Each scheme check gets past its deploy and its first refusal; this stub refuses every POST the same way, so the
        // second refusal is where it stops.
        // METHOD needs no signature, so against this stub it passes once its deploy is accepted.
        for id in ["OPT/WEBHOOK-GITHUB", "OPT/WEBHOOK-STRIPE", "OPT/WEBHOOK-SLACK", "OPT/WEBHOOK-STANDARD"] {
            assert!(r.detail(id).contains("a signature made with another key"), "{id} stopped early:\n{}", r.dump());
        }
        let seen = deploys.lock().unwrap().clone();
        assert_eq!(seen.len(), 5, "one deploy per check: {seen:?}");
        for t in &seen {
            assert_eq!(t.contains("runs_as=owner"), runs_as_owner, "{t}");
            assert!(t.contains("object=deny"), "a receiver deployed with the default object grant: {t}");
            assert!(t.contains("compose=deny"), "a receiver deployed with the default compose grant: {t}");
            assert!(t.contains("http=true") && t.contains("verify="), "the deploy lost its webhook parameters: {t}");
        }
    }
}

#[test]
fn webhook_keys_and_standard_message_ids_are_random_and_unleaked() {
    let mut runs = Vec::new();
    let mut std_ids = Vec::new();
    for _ in 0..2 {
        let (srv, log) = webhook_stub(WhMode::Refuse);
        let r = webhook_run(&srv, "OPT/WEBHOOK-");
        assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "PASS", "{}", r.dump());
        assert_eq!(r.tag("OPT/WEBHOOK-STANDARD"), "FAIL", "{}", r.dump());
        let entries = wh_entries(&log);

        // Standard-webhooks message id uniqueness & non-leakage.
        let std_key = wh_keys(&entries).into_iter().find(|(n, _)| n == "confwh-standardwebhooks").unwrap().1;
        let std_raw = secret_key_bytes(&std_key);
        assert_eq!(std_raw.len(), 32, "the standard-webhooks key is not 32 bytes: {std_key}");
        let run_ids: Vec<String> = entries
            .iter()
            .filter(|(m, ..)| m == "HDR")
            .map(|(_, _, b)| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert!(!run_ids.is_empty(), "no delivery carried a webhook-id");
        for id in &run_ids {
            for needle in [hex_of(&std_raw), hex_of(&std_raw[..8]), std_key.trim_start_matches("whsec_").to_string()] {
                assert!(!id.contains(&needle), "the webhook-id carries key material: {id}");
            }
        }
        std_ids.push(run_ids[0].clone());
        runs.push(entries);
    }
    assert_ne!(std_ids[0], std_ids[1], "the webhook-id repeated across runs");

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
            let name = t.trim_start_matches("/act/").split(':').next().unwrap().to_string();
            let key = &keys.iter().find(|(n, _)| *n == name).unwrap().1;
            let raw = secret_key_bytes(key);
            for needle in [
                key.clone(),
                key.trim_start_matches("whsec_").to_string(),
                hex_of(&raw),
                hex_of(&raw[..8]),
                hex_of(&raw[..4]),
            ] {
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
                            assert!(
                                !hay.contains(&needle),
                                "{name}: the key carries the marker's pid or timestamp {needle}: {hay}"
                            );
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
fn webhook_teardown_on_fail_pass_and_refused_deploy() {
    // Failing checks still delete both verb and secret.
    {
        let (srv, log) = webhook_stub(WhMode::Refuse);
        let r = webhook_run(&srv, "OPT/WEBHOOK-");
        let entries = wh_entries(&log);
        for (id, name) in WH_CHECKS {
            if id != "OPT/WEBHOOK-METHOD" {
                assert_eq!(r.tag(id), "FAIL", "{id}: {}", r.dump());
            }
            assert_torn_down(&entries, name, id);
        }
    }

    // Passing checks delete both verb and secret.
    {
        let (srv, log) = webhook_stub(WhMode::Verify);
        let r = webhook_run(&srv, "OPT/WEBHOOK-");
        assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "PASS", "{}", r.dump());
        assert_eq!(r.tag("OPT/WEBHOOK-GITHUB"), "PASS", "{}", r.dump());
        let entries = wh_entries(&log);
        assert_torn_down(&entries, "confwhmethod", "OPT/WEBHOOK-METHOD");
        assert_torn_down(&entries, "confwh-github", "OPT/WEBHOOK-GITHUB");
    }

    // Refused deploy still deletes the pre-written secret.
    {
        let (srv, log) = webhook_stub(WhMode::DeployRefused);
        let r = webhook_run(&srv, "OPT/WEBHOOK-");
        let entries = wh_entries(&log);
        for (id, name) in WH_CHECKS {
            assert_ne!(r.tag(id), "PASS", "{id}: {}", r.dump());
            let put = wh_secret_pos(&entries, "PUT", name).unwrap_or_else(|| panic!("{id}: no secret write"));
            assert!(
                wh_secret_pos(&entries, "DELETE", name).is_some_and(|i| i > put),
                "{id}: the secret {name} written before the refused deploy was left behind"
            );
        }
    }
}

#[test]
fn webhook_teardown_failure_fails_passing_check_without_masking_failing_check() {
    // Passing check turns FAIL and names teardown.
    {
        let (srv, log) = webhook_stub(WhMode::VerbDeleteFails);
        let r = webhook_run(&srv, "OPT/WEBHOOK-METHOD");
        let (verb, secret) = assert_torn_down(&wh_entries(&log), "confwhmethod", "OPT/WEBHOOK-METHOD");
        assert!(secret > verb, "the secret delete must follow the failed verb delete");
        assert_eq!(r.tag("OPT/WEBHOOK-METHOD"), "FAIL", "a leftover public receiver must not pass: {}", r.dump());
        let d = r.detail("OPT/WEBHOOK-METHOD").to_ascii_lowercase();
        assert!(
            d.contains("teardown") || d.contains("delet") || d.contains("clean"),
            "the failure does not name the teardown: {d}"
        );
    }

    // Failing check keeps its own failure reason.
    {
        let (srv, log) = webhook_stub(WhMode::VerbDeleteFails);
        let r = webhook_run(&srv, "OPT/WEBHOOK-GITHUB");
        let (verb, secret) = assert_torn_down(&wh_entries(&log), "confwh-github", "OPT/WEBHOOK-GITHUB");
        assert!(secret > verb, "the secret delete must follow the failed verb delete");
        assert_eq!(r.tag("OPT/WEBHOOK-GITHUB"), "FAIL", "{}", r.dump());
        assert!(
            r.detail("OPT/WEBHOOK-GITHUB").contains("a signature made with another key"),
            "the check's own verdict was masked: {}",
            r.dump()
        );
    }
}

// ---- OPT/WSCOPE-PATCH accessor deploy -----------------------------------------------------------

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
fn patch_server(
    dispatches_accessors: bool,
    accessor_verbs: bool,
    accessor_status: u16,
) -> (stub::Stub, Arc<Mutex<PatchState>>) {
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
            ("POST", "/act/modules") => {
                let verb = req.query("verb").unwrap_or_default();
                st.deploys.push(verb.clone());
                match (verb.ends_with(":update"), accessor_status) {
                    (true, 400) => Reply::json(400, json!({"title": "reserved name", "restact_code": "invalid-input"})),
                    (true, code) => Reply::json(code, json!({})),
                    (false, _) => Reply::json(201, json!({})),
                }
            }
            ("PUT", p) if p.starts_with("/act/wspatch/") => {
                st.objects.insert(p.to_string(), String::from_utf8_lossy(&req.body).into_owned());
                Reply::json(201, json!({}))
            }
            ("GET", p) if p.starts_with("/act/wspatch/") => match st.objects.get(p) {
                Some(b) => Reply::json(200, serde_json::from_str(b).unwrap_or(json!({}))),
                None => Reply::json(404, json!({"title": "not found"})),
            },
            ("DELETE", p) if p.starts_with("/act/wspatch/") => match st.objects.remove(p) {
                Some(_) => Reply::empty(204),
                None => Reply::json(404, json!({"title": "not found"})),
            },
            ("PATCH", p) if p.starts_with("/act/wspatch/") => {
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
fn wscope_patch_accessor_deploy_matrix() {
    let dir = tempfile::tempdir().unwrap();
    let env = patch_cell_env(dir.path());
    #[allow(clippy::type_complexity, reason = "a table row; a named struct would only repeat the column list")]
    let cases: &[(&str, bool, bool, u16, &str, Option<&str>, usize, Option<usize>)] = &[
        (
            "missing bare-path-accessor-dispatch",
            false,
            true,
            400,
            "SKIP",
            Some("bare-path-accessor-dispatch"),
            0,
            Some(0),
        ),
        ("missing active-properties", true, false, 200, "SKIP", Some("active-properties"), 0, Some(0)),
        ("refused accessor deploy fails", true, true, 400, "FAIL", None, 1, None),
        ("accepted accessor deploy passes", true, true, 200, "PASS", None, 1, Some(3)),
    ];
    for &(label, dispatch, active, status, want_tag, needle, want_deploys, want_patches) in cases {
        let (srv, state) = patch_server(dispatch, active, status);
        let r = run_conformance(&srv.base, &as_env(&env));
        assert_eq!(r.tag("OPT/WSCOPE-PATCH"), want_tag, "{label}: {}", r.dump());
        if let Some(n) = needle {
            assert!(r.detail("OPT/WSCOPE-PATCH").contains(n), "{label}: {}", r.dump());
        }
        assert_eq!(updates_deployed(&state), want_deploys, "{label}: {}", r.dump());
        if let Some(p) = want_patches {
            assert_eq!(state.lock().unwrap().patches.len(), p, "{label}: {}", r.dump());
        }
    }
}

// ---- write-scope cells skip without the features they use (restactd#1936) -------------------------

/// Advertises the write scope plus `extra`. Deploys answer `201`, `OPTIONS` on `/props` answers `props`, anything else `404`.
fn wscope_server(extra: &[&str], props: u16) -> stub::Stub {
    let mut features = vec!["invocation-write-scope"];
    features.extend_from_slice(extra);
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(features);
    serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/act/modules") => Reply::json(201, json!({})),
        ("OPTIONS", p) if p.ends_with("/props") => Reply::empty(props).with_header("allow", "GET, HEAD, PUT, OPTIONS"),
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
fn wscope_set_bytes_and_shared_feature_gating_matrix() {
    #[allow(clippy::type_complexity, reason = "a table row; a named struct would only repeat the column list")]
    let skip_cases: &[(&str, &[&str], u16, &str, &[&str], &str)] = &[
        (
            "set-bytes without object-binary-write",
            &[],
            404,
            "OPT/WSCOPE-SETBYTES",
            &["OPT/WSCOPE-SETBYTES", "OPT/WSCOPE-SETBYTESAT"],
            "object-binary-write",
        ),
        // The fixture also reads bytes, so the set-bytes cells skip without `object-binary` too.
        (
            "set-bytes without object-binary",
            &["object-binary-write"],
            404,
            "OPT/WSCOPE-SETBYTES",
            &["OPT/WSCOPE-SETBYTES", "OPT/WSCOPE-SETBYTESAT"],
            "object-binary",
        ),
        ("shared without data-properties", &[], 404, "OPT/WSCOPE-SHARED", &["OPT/WSCOPE-SHARED"], "data-properties"),
        // As `OPT/DATAPLANE-04` does: a server that declares data properties in its own configuration need not
        // expose `props`, so the cell that declares through it does not apply.
        (
            "shared without exposed props",
            &["data-properties"],
            404,
            "OPT/WSCOPE-SHARED",
            &["OPT/WSCOPE-SHARED"],
            "props",
        ),
    ];
    for &(label, extra, props, only, ids, needle) in skip_cases {
        let srv = wscope_server(extra, props);
        let r = wscope_run(&srv, only);
        for id in ids {
            assert_eq!(r.tag(id), "SKIP", "{label} ({id})\n{}", r.dump());
            assert!(r.detail(id).contains(needle), "{label} ({id}): {}\n{}", r.detail(id), r.dump());
        }
    }

    // Only a `404` says `props` is not exposed; any other refusal is the server failing the check.
    for props in [500, 401, 403, 405] {
        let srv = wscope_server(&["data-properties"], props);
        let r = wscope_run(&srv, "OPT/WSCOPE-SHARED");
        assert_eq!(r.tag("OPT/WSCOPE-SHARED"), "FAIL", "props OPTIONS {props}\n{}", r.dump());
        assert!(r.detail("OPT/WSCOPE-SHARED").contains(&props.to_string()), "props OPTIONS {props}\n{}", r.dump());
    }

    // The gates name tokens a server advertises: with them the cells run (and fail here, on the stub's `404` seed).
    let srv = wscope_server(&["object-binary-write", "object-binary", "data-properties"], 200);
    for (only, ids) in [
        ("OPT/WSCOPE-SETBYTES", &["OPT/WSCOPE-SETBYTES", "OPT/WSCOPE-SETBYTESAT"][..]),
        ("OPT/WSCOPE-SHARED", &["OPT/WSCOPE-SHARED"][..]),
    ] {
        let r = wscope_run(&srv, only);
        for id in ids {
            assert_eq!(r.tag(id), "FAIL", "advertised ({id})\n{}", r.dump());
        }
    }
}

// ---- `OPTIONS` on `props` decides whether a check may declare through it ---------------------------

/// Method and path of each request the stub saw, in order.
type Requests = Arc<Mutex<Vec<(String, String)>>>;

fn saw(requests: &Requests, method: &str, path: &str) -> bool {
    requests.lock().unwrap().iter().any(|(m, p)| m == method && p == path)
}

/// A server good enough for CORE/META-ENTRY to reach its `props` and source-language legs.
/// `props` is the status and `Allow` of `OPTIONS` on `/props`, `props_put` the status of its `PUT`;
/// `js_media_type` is the JavaScript verb's `sourceMediaType`.
fn meta_server(props: (u16, &'static str), props_put: u16, js_media_type: &'static str) -> (stub::Stub, Requests) {
    let requests = Requests::default();
    let seen = requests.clone();
    let verb = json!({"name": "v", "kind": "action", "capabilities": {"interfaces": []}});
    let routes = ["conf:wc", "confmeta:og", "confmeta:od", "confmeta:props", "confmeta:js"];
    let entries: Vec<Value> = routes.iter().map(|r| json!({"route": r, "verb": verb})).collect();
    let mut doc = discovery_doc(Value::Array(entries));
    doc["service"]["features"] = json!(["code-management", "data-properties", "source-languages"]);
    let srv = serve(move |req: &Req| {
        let path = stub::percent_decode(req.path());
        seen.lock().unwrap().push((req.method.clone(), path.clone()));
        let meta_route = path.strip_prefix("/act/").and_then(|p| p.strip_suffix("/meta"));
        match (req.method.as_str(), path.as_str()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("OPTIONS", _) if meta_route.is_some() => Reply::empty(204).with_header("allow", "GET, HEAD, OPTIONS"),
            ("GET", _) if meta_route.is_some() => {
                let route = meta_route.unwrap_or_default();
                let mut meta = json!({"route": route, "verb": verb});
                if route == "confmeta:js" {
                    meta["sourceMediaType"] = json!(js_media_type);
                }
                Reply::json(200, meta)
            }
            ("PUT", p) if p.ends_with("/policy") => Reply::empty(204),
            ("OPTIONS", p) if p.ends_with("/props") => Reply::empty(props.0).with_header("allow", props.1),
            ("PUT", p) if p.ends_with("/props") => Reply::empty(props_put),
            _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
        }
    });
    (srv, requests)
}

#[test]
fn meta_entry_props_leg_matrix() {
    const ID: &str = "CORE/META-ENTRY";
    const PROPS: &str = "/act/confmeta:props/props";
    struct Cell {
        label: &'static str,
        props: (u16, &'static str),
        props_put: u16,
        js_media_type: &'static str,
        credential: bool,
        want: &'static str,
        detail: &'static [&'static str],
        put_sent: bool,
        js_read: bool,
    }
    let ok = Cell {
        label: "exposed",
        props: (204, "GET, HEAD, PUT, OPTIONS"),
        props_put: 204,
        js_media_type: JS,
        credential: true,
        want: "PASS",
        detail: &[],
        put_sent: true,
        js_read: true,
    };
    let absent = Cell { props: (404, ""), props_put: 404, detail: &["props"], put_sent: false, ..ok };
    let broken = |label, status, detail| Cell {
        label,
        props: (status, "GET, HEAD, PUT, OPTIONS"),
        want: "FAIL",
        detail,
        put_sent: false,
        js_read: false,
        ..ok
    };
    let cells = [
        Cell { label: "props not exposed", ..absent },
        Cell {
            label: "props not exposed, one reader",
            credential: false,
            detail: &["props", "two distinct readers"],
            ..absent
        },
        Cell { label: "exposed, one reader", credential: false, detail: &["two distinct readers"], ..ok },
        Cell {
            label: "props not exposed, bad JavaScript meta",
            js_media_type: "text/plain",
            want: "FAIL",
            detail: &["sourceMediaType"],
            ..absent
        },
        // A server may restrict a property's methods: this leg needs `PUT` and never `GET`.
        Cell { label: "read-only props", props: (204, "GET, HEAD, OPTIONS"), props_put: 405, ..absent },
        Cell { label: "write-only props", props: (204, "PUT, OPTIONS"), ..ok },
        broken("props OPTIONS 401", 401, &["401"]),
        broken("props OPTIONS 403", 403, &["403"]),
        broken("props OPTIONS 405", 405, &["405"]),
        broken("props OPTIONS 500", 500, &["500"]),
        Cell { label: "props exposed", ..ok },
        Cell {
            label: "exposed props refuses the PUT",
            props_put: 404,
            want: "FAIL",
            detail: &["404"],
            js_read: false,
            ..ok
        },
    ];
    let dir = tempfile::tempdir().unwrap();
    let mut fixtures = with_all_fixtures(dir.path());
    fixtures.push(("RESTACT_FIX_OBJPROBE", dummy_fixture(dir.path(), "objprobe.wasm")));
    let mut wrong = Vec::new();
    for cell in cells {
        let (srv, requests) = meta_server(cell.props, cell.props_put, cell.js_media_type);
        let mut env = as_env(&fixtures);
        env.push(("RESTACT_CONFORMANCE_NO_SETUP", "1"));
        env.push(("RESTACT_CONFORMANCE_ONLY", ID));
        if cell.credential {
            env.push(("RESTACT_CONFORMANCE_TOKEN", "run-tok"));
        }
        let r = run_conformance(&srv.base, &env);
        let mut bad = Vec::new();
        if r.tag(ID) != cell.want {
            bad.push(format!("want {}", cell.want));
        }
        bad.extend(cell.detail.iter().filter(|n| !r.detail(ID).contains(**n)).map(|n| format!("detail lacks {n:?}")));
        // The `props` answers are only exercised if the runner asked.
        if !saw(&requests, "OPTIONS", PROPS) {
            bad.push("OPTIONS on props was never sent".to_string());
        }
        if saw(&requests, "PUT", PROPS) != cell.put_sent {
            bad.push(format!("want props PUT sent = {}", cell.put_sent));
        }
        if cell.js_read && !(saw(&requests, "POST", "/act/modules") && saw(&requests, "GET", "/act/confmeta:js/meta")) {
            bad.push("the JavaScript verb's meta was never read".to_string());
        }
        if !bad.is_empty() {
            wrong.push(format!("{}: {} {}\n    {}", cell.label, r.tag(ID), r.detail(ID), bad.join("; ")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn props_options_decide_skip_or_fail() {
    const ID: &str = "OPT/DATAPROP-SHAPE-01";
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(["data-properties"]);
    let dir = tempfile::tempdir().unwrap();
    let fixtures = with_all_fixtures(dir.path());
    let mut env = as_env(&fixtures);
    env.push(("RESTACT_CONFORMANCE_NO_SETUP", "1"));
    env.push(("RESTACT_CONFORMANCE_ONLY", ID));
    let mut wrong = Vec::new();
    const RW: &str = "GET, HEAD, PUT, OPTIONS";
    let cases = [
        (404, "", "SKIP", "404"),
        (204, "GET, HEAD, OPTIONS", "SKIP", "PUT"),
        (204, "PUT, OPTIONS", "SKIP", "GET"),
        (401, RW, "FAIL", "401"),
        (403, RW, "FAIL", "403"),
        (405, RW, "FAIL", "405"),
        (500, RW, "FAIL", "500"),
    ];
    for (props, allow, want, detail) in cases {
        let requests = Requests::default();
        let (seen, doc) = (requests.clone(), doc.clone());
        let srv = serve(move |req: &Req| {
            let path = stub::percent_decode(req.path());
            seen.lock().unwrap().push((req.method.clone(), path.clone()));
            match (req.method.as_str(), path.as_str()) {
                (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
                ("POST", "/act/modules") => Reply::json(201, json!({})),
                ("OPTIONS", "/act/dp-shape:op/props") => Reply::empty(props).with_header("allow", allow),
                _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
            }
        });
        let r = run_conformance(&srv.base, &env);
        assert!(saw(&requests, "OPTIONS", "/act/dp-shape:op/props"), "props OPTIONS {props}\n{}", r.dump());
        if r.tag(ID) != want || !r.detail(ID).contains(detail) {
            wrong.push(format!("props OPTIONS {props} ({allow}): want {want}, got {} {}", r.tag(ID), r.detail(ID)));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// (check id, the route whose props it writes, whether alice owns that route). A `*` stands for the run's own id.
const PROPS_WRITERS: [(&str, &str, bool); 24] = [
    ("OPT/DATAPROP-01", "dp-shared*/{id}:bump", false),
    ("OPT/DATAPROP-02", "dp-final/{id}:bump", false),
    ("OPT/DATAPROP-03", "dp-acl/{id}:bump", false),
    ("OPT/DATAPROP-SHARED-RACE", "dp-race*/{id}:bump", false),
    ("OPT/PUTNULL-FINAL", "dp-nfinal/{id}:bump", false),
    ("OPT/PROPDEF-01", "dp-default:carry", false),
    ("OPT/PROPDEF-02", "cinh:decl", true),
    ("OPT/PROPDEF-03", "dp-absent:carry", false),
    ("OPT/CAS-INHERITED", "confcasinh*:swap", false),
    ("OPT/CAS-DEFAULT", "confcasdef*:swap", false),
    ("OPT/DATAPROP-ADDUP-01", "cadd*/{id}:op", true),
    ("OPT/DATAPROP-KEPT-01", "ckept*/{id}:op", true),
    ("OPT/OBJBIND-KEPT-RULE", "ckeptb*/{id}:op", true),
    ("OPT/DATAPROP-MAXBYTES-01", "cmaxb*/{id}:a", true),
    ("OPT/DATAPROP-NARROW-01", "cnar/{id}:op", true),
    ("OPT/DATAPROP-NARROW-02", "cnar/{id}:op", true),
    ("OPT/DATAPROP-NARROW-03", "cnarv/{id}:setter", true),
    ("AUTHZ/ANCESTOR-CLAIM-VERB-FRAME", "acgv/{id}:bump", true),
    ("AUTHZ/UPDATE-COMPARE-ACL", "confupdacl*/{id}:swap", true),
    ("AUTHZ/OBJLIST-FILTER", "confvault/{id}:op", true),
    ("AUTHZ/OBJLIST-PREFIX", "confpvault/{id}:op", true),
    ("ACL/PROP-MATCHER", "confmail/{id}:op", true),
    ("OBJ/SET-SUBJECT", "ssub*j/{id}:claim", true),
    ("OBJ/SET-SUBJECT-PY", "ssub*p/{id}:claim", true),
];

const PROPS_WRITER_FEATURES: [&str; 15] = [
    "data-properties",
    "property-max-bytes",
    "object-cas",
    "object-update",
    "object-binding",
    "put-null-removes",
    "property-inheritance",
    "object-data-access",
    "ancestor-creation-guard",
    "object-listing",
    "object-listing-prefix",
    "prop-matchers",
    "object-policy",
    "object-set-subject",
    "readers-matchers",
];

/// Whether `path` is the `props` of `route`, whose `*` matches any run id.
fn is_props_of(path: &str, route: &str) -> bool {
    let Some(r) = path.strip_prefix("/act/").and_then(|p| p.strip_suffix("/props")) else { return false };
    match route.split_once('*') {
        Some((head, tail)) => r.strip_prefix(head).is_some_and(|rest| rest.ends_with(tail)),
        None => r == route,
    }
}

/// Each check runs alone, so a request on a shared route is its own. Alice's verbs answer `404` to anyone else, as a
/// server with private verbs may: a check that asks about their props without her credential would skip a server that
/// does expose them.
#[test]
fn checks_that_write_props_skip_only_where_props_takes_no_put() {
    const RW: &str = "GET, HEAD, PUT, OPTIONS";
    // (OPTIONS status, Allow, tag, what the detail names); no tag: the check goes on to its PUT.
    let answers = [
        (404, "", Some("SKIP"), "404"),
        (204, "GET, HEAD, OPTIONS", Some("SKIP"), "PUT"),
        (500, RW, Some("FAIL"), "500"),
        (204, RW, None, ""),
    ];
    let doc = compose_doc(false, &PROPS_WRITER_FEATURES);
    let mut wrong = Vec::new();
    for (id, route, alices) in PROPS_WRITERS {
        for (code, allow, want, needle) in answers {
            let requests = Requests::default();
            let (seen, doc) = (requests.clone(), doc.clone());
            let srv = serve(move |req: &Req| {
                let path = stub::percent_decode(req.path());
                let owner = !alices || req.header("authorization") == Some("Bearer alice-tok");
                if owner {
                    seen.lock().unwrap().push((req.method.clone(), path.clone()));
                }
                match (req.method.as_str(), path.as_str()) {
                    (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
                    ("POST", "/act/modules") => Reply::json(201, json!({})),
                    ("OPTIONS", p) if owner && is_props_of(p, route) => Reply::empty(code).with_header("allow", allow),
                    // A verb policy has no instance for `prop:` to name.
                    ("PUT", p) if p.ends_with("/policy") && String::from_utf8_lossy(&req.body).contains("prop:") => {
                        Reply::json(400, json!({"title": "bad request", "restact_code": "invalid-input"}))
                    }
                    ("PUT", _) if owner => Reply::empty(204),
                    _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
                }
            });
            let r = compose_run_with(&srv, id, &[("RESTACT_TOKEN_OPERATOR", "op-tok")]);
            let sent =
                |method: &str| requests.lock().unwrap().iter().any(|(m, p)| m == method && is_props_of(p, route));
            let mut bad = Vec::new();
            match want {
                Some(tag) if r.tag(id) != tag || !r.detail(id).contains(needle) => {
                    bad.push(format!("want {tag} naming {needle:?}"));
                }
                Some("SKIP") if !r.detail(id).contains("props") => bad.push("the skip does not name props".to_string()),
                None if matches!(r.tag(id), "SKIP" | "MISSING") => {
                    bad.push("did not run though props takes a PUT".to_string());
                }
                _ => {}
            }
            if !sent("OPTIONS") {
                bad.push("OPTIONS on props was never sent as the verb's owner".to_string());
            }
            if sent("PUT") != want.is_none() {
                bad.push(format!("want props PUT sent = {}", want.is_none()));
            }
            if !bad.is_empty() {
                let got = format!("{} {}", r.tag(id), r.detail(id));
                wrong.push(format!("{id}, OPTIONS {code} ({allow}): {got}\n    {}", bad.join("; ")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Only the per-property leg needs props: without them the object `$policy` leg still runs and can fail, and the pass
/// says what it left out.
#[test]
fn readers_matcher_refusal_leaves_out_only_its_props_leg() {
    const ID: &str = "AUTHZ/READERS-MATCHER-REFUSED-ELSEWHERE";
    const OBJECT: &str = "/act/confrdobj/1";
    const PROPS: &str = "/act/conf:rdn/props";
    const RW: &str = "GET, HEAD, PUT, OPTIONS";
    // (OPTIONS status, Allow, the path that wrongly accepts the matcher, tag, what the detail names, props PUT sent)
    let cases = [
        (404, "", "", "PASS", "404", false),
        (204, "GET, HEAD, OPTIONS", "", "PASS", "PUT on a verb's props", false),
        (500, RW, "", "FAIL", "500", false),
        (204, RW, "", "PASS", "", true),
        (404, "", OBJECT, "FAIL", "wanted 400", false),
        (204, RW, PROPS, "FAIL", "wanted 400", true),
    ];
    let mut wrong = Vec::new();
    for (code, allow, accepts, want, needle, put) in cases {
        let requests = Requests::default();
        let (seen, doc) = (requests.clone(), compose_doc(false, &PROPS_WRITER_FEATURES));
        let srv = serve(move |req: &Req| {
            let path = stub::percent_decode(req.path());
            let owner = req.header("authorization") == Some("Bearer alice-tok");
            if owner {
                seen.lock().unwrap().push((req.method.clone(), path.clone()));
            }
            let matcher = String::from_utf8_lossy(&req.body).contains("readers:");
            match (req.method.as_str(), path.as_str()) {
                (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
                ("POST", "/act/modules") => Reply::json(201, json!({})),
                ("OPTIONS", PROPS) if owner => Reply::empty(code).with_header("allow", allow),
                ("PUT", p) if owner && matcher && p != accepts => {
                    Reply::json(400, json!({"title": "bad request", "restact_code": "invalid-input"}))
                }
                ("PUT", _) if owner => Reply::empty(204),
                _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
            }
        });
        let r = compose_run(&srv, ID);
        // A check that fails on the object leg need not reach the props one.
        let asked = saw(&requests, "OPTIONS", PROPS) || accepts == OBJECT;
        let object = saw(&requests, "PUT", OBJECT);
        let put_sent = saw(&requests, "PUT", PROPS);
        if r.tag(ID) != want || !r.detail(ID).contains(needle) || !asked || !object || put_sent != put {
            wrong.push(format!(
                "OPTIONS {code} ({allow}), accepted by {accepts:?}: want {want} naming {needle:?}, props PUT = {put}; got {} {}, OPTIONS as owner = {asked}, object PUT = {object}, props PUT = {put_sent}",
                r.tag(ID),
                r.detail(ID)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// OPT/DATAPROP-NARROW-02 replaces the verb its sibling deployed: `200` and `201` both go on to props, and a refused
/// deploy fails the check instead of passing for a server without props.
#[test]
fn narrow_02_judges_its_deploy_before_it_asks_for_props() {
    const ID: &str = "OPT/DATAPROP-NARROW-02";
    const PROPS: &str = "/act/cnar/{id}:op/props";
    for (deploy, options, props_put) in [(200, 204, true), (201, 204, true), (500, 404, false)] {
        let requests = Requests::default();
        let (seen, doc) = (requests.clone(), compose_doc(false, &["data-properties"]));
        let srv = serve(move |req: &Req| {
            let path = stub::percent_decode(req.path());
            seen.lock().unwrap().push((req.method.clone(), path.clone()));
            match (req.method.as_str(), path.as_str()) {
                (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
                ("POST", "/act/modules") => Reply::json(deploy, json!({})),
                ("OPTIONS", PROPS) => Reply::empty(options).with_header("allow", "GET, HEAD, PUT, OPTIONS"),
                ("PUT", _) => Reply::empty(204),
                _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
            }
        });
        let r = compose_run(&srv, ID);
        assert_eq!(saw(&requests, "PUT", PROPS), props_put, "deploy {deploy}: {}", r.dump());
        if !props_put {
            assert_eq!(r.tag(ID), "FAIL", "deploy {deploy}: {}", r.dump());
            assert!(r.detail(ID).contains("500"), "deploy {deploy}: {}", r.dump());
        }
    }
}

/// When a stub wrongly accepts what a policy leg expects it to refuse.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Accepts {
    Never,
    OnceDeclared,
    Always,
}

/// The policy legs of these two checks need no props, so a server without props still fails on a policy fault.
#[test]
fn policy_legs_run_and_can_fail_without_props() {
    use Accepts::{Always, Never, OnceDeclared};
    const FACETS: &str = "AUTHZ/COND-VERB-FACETS";
    const MATCHER: &str = "ACL/PROP-MATCHER";
    // (check, OPTIONS status on props, when the policy leg wrongly accepts, tag, what the detail names)
    let cases = [
        (FACETS, 404, Never, "PASS", "props leg not run"),
        (FACETS, 404, Always, "FAIL", "412"),
        (FACETS, 500, Never, "FAIL", "500"),
        (FACETS, 204, Never, "PASS", ""),
        (MATCHER, 404, Never, "SKIP", "props"),
        (MATCHER, 404, Always, "FAIL", "wanted 400"),
        (MATCHER, 204, Never, "PASS", ""),
        (MATCHER, 204, OnceDeclared, "FAIL", "wanted 400"),
    ];
    let mut wrong = Vec::new();
    for (id, code, fault, want, needle) in cases {
        let requests = Requests::default();
        let (seen, doc) = (requests.clone(), compose_doc(false, &["prop-matchers", "verb-conditional-requests"]));
        // One version per path: the validator of a facet changes with each accepted write.
        let versions: Mutex<std::collections::HashMap<String, u32>> = Mutex::default();
        let srv = serve(move |req: &Req| {
            let path = stub::percent_decode(req.path());
            seen.lock().unwrap().push((req.method.clone(), path.clone()));
            let mut versions = versions.lock().unwrap();
            let declared = versions.get("/act/confmail/{id}:op/props").is_some_and(|writes| *writes > 0);
            let accepts = fault == Always || fault == OnceDeclared && declared;
            let v = versions.entry(path.clone()).or_default();
            let bad = |status| Reply::json(status, json!({"title": "refused", "restact_code": "invalid-input"}));
            match (req.method.as_str(), path.as_str()) {
                (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
                ("POST", "/act/modules") => Reply::json(201, json!({})),
                ("OPTIONS", _) => Reply::empty(code).with_header("allow", "GET, HEAD, PUT, OPTIONS"),
                ("PUT", _) if !accepts && String::from_utf8_lossy(&req.body).contains("{\"execute\":[\"prop:") => {
                    bad(400)
                }
                ("PUT", _) if !accepts && req.header("if-match").is_some_and(|t| t != format!("\"v{v}\"")) => bad(412),
                ("PUT", _) => {
                    *v += 1;
                    Reply::empty(204).with_header("etag", &format!("\"v{v}\""))
                }
                ("GET", "/act/confmail/1") if req.header("authorization") == Some("Bearer bob-tok") => {
                    Reply::json(200, json!({"for": "bob", "body": "private note"}))
                }
                ("GET", "/act/confmail/1") => Reply::json(200, json!({"for": "bob"})),
                ("GET", p) if p.starts_with("/act/confcvf-") => {
                    Reply::json(200, json!({})).with_header("etag", &format!("\"v{v}\""))
                }
                _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
            }
        });
        let r = compose_run(&srv, id);
        let put = requests.lock().unwrap().iter().any(|(m, p)| m == "PUT" && p.ends_with("/props"));
        if r.tag(id) != want || !r.detail(id).contains(needle) || put != (code == 204) {
            wrong.push(format!(
                "{id}, OPTIONS {code}, policy fault {fault:?}: want {want} naming {needle:?}; got {} {}, props PUT = {put}",
                r.tag(id),
                r.detail(id)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ---- checks that need runs-as-owner or composition besides their own token -------------------------

/// A check, the tokens it needs besides its own, and text every deploy it opens with contains.
struct Needs {
    id: &'static str,
    tokens: &'static [&'static str],
    deploy: [&'static str; 2],
}

const NEEDS: [Needs; 12] = [
    Needs {
        id: "COMPOSE/PATTERN-RAO",
        tokens: &["runs-as-owner", "composition"],
        deploy: ["verb=dest:accept", "runs_as=owner"],
    },
    Needs { id: "OPT/ADMIN-REOWN-02", tokens: &["runs-as-owner"], deploy: ["verb=confrw2", "runs_as=owner"] },
    Needs { id: "IDENT/INVOKER", tokens: &["runs-as-owner"], deploy: ["verb=inv:who", "runs_as=owner"] },
    Needs { id: "IDENT/INVOKER-PY", tokens: &["runs-as-owner"], deploy: ["verb=invpy:who", "runs_as=owner"] },
    Needs {
        id: "IDENT/INVOKER-CHAIN",
        tokens: &["runs-as-owner", "composition"],
        deploy: ["verb=invca:hook", "runs_as=owner"],
    },
    Needs { id: "IDENT/INVOKER-PAIRWISE", tokens: &["runs-as-owner"], deploy: ["verb=ipw", "lang=text/javascript"] },
    Needs { id: "IDENT/INVOKER-PAIRWISE-PY", tokens: &["runs-as-owner"], deploy: ["verb=ipw", "lang=text/x-python"] },
    Needs { id: "OPT/VND-04", tokens: &["composition"], deploy: ["verb=vnd4hall:go", "calls="] },
    Needs { id: "OPT/VND-05", tokens: &["composition"], deploy: ["verb=vnd5hall:go", "calls="] },
    Needs { id: "AUTHZ/VND-EXEC-COMPOSE", tokens: &["composition"], deploy: ["verb=vndx2:accept", ""] },
    Needs { id: "CORE/METH-05", tokens: &["composition"], deploy: ["verb=conf:fnpure", "calls="] },
    Needs { id: "CORE/CALLS-SCHEME-01", tokens: &["composition"], deploy: ["verb=conf-cs:a", "calls="] },
];

/// A server without `missing`: it refuses `calls=` with `501` and `runs_as` with `400` when it lacks their token. With
/// `composition`, a URL in `calls` and a function that declares a call are refused `400`.
fn needs_server(missing: Option<&'static str>, seen: Seen) -> stub::Stub {
    let has = move |tok: &str| missing != Some(tok);
    let mut extra =
        vec!["compose-patterns", "verb-not-deployed", "admin-reown", "identity-invoker", "identity-subject-kind"];
    if has("runs-as-owner") {
        extra.push("runs-as-owner");
    }
    let doc = compose_doc(has("composition"), &extra);
    let problem = |status, code: &str| Reply::json(status, json!({"title": "refused", "restact_code": code}));
    serve(move |req: &Req| {
        seen.lock().unwrap().push(format!("{} {}", req.method, stub::percent_decode(&req.target)));
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => match req.query("calls") {
                Some(_) if !has("composition") => problem(501, "unsupported-feature"),
                Some(c) if c.contains("://") => problem(400, "invalid-input"),
                Some(_) if req.query("kind").as_deref() == Some("function") => problem(400, "invalid-call-graph"),
                _ if req.query("runs_as").is_some() && !has("runs-as-owner") => problem(400, "invalid-input"),
                _ => Reply::json(201, json!({})),
            },
            _ => problem(404, "not-found"),
        }
    })
}

#[test]
fn checks_skip_without_each_token_they_need_and_run_without_the_others() {
    let mut wrong = Vec::new();
    for missing in [Some("runs-as-owner"), Some("composition"), None] {
        for n in &NEEDS {
            let seen: Seen = Arc::default();
            let srv = needs_server(missing, seen.clone());
            let r = compose_run_with(
                &srv,
                n.id,
                &[("RESTACT_TOKEN_OPERATOR", "op-tok"), ("RESTACT_TOKEN_GROUPS", "gina-tok")],
            );
            let gated = missing.filter(|m| n.tokens.contains(m));
            let sent = seen.lock().unwrap().iter().any(|l| n.deploy.iter().all(|d| l.contains(d)));
            let mut bad = Vec::new();
            match gated {
                Some(tok) if r.tag(n.id) != "SKIP" || !r.detail(n.id).contains(tok) => {
                    bad.push(format!("want SKIP naming {tok}"));
                }
                None if matches!(r.tag(n.id), "SKIP" | "MISSING") => bad.push("want it to run".to_string()),
                _ => {}
            }
            if sent != gated.is_none() {
                bad.push(format!("want its deploy sent = {}", gated.is_none()));
            }
            // These two pass on a server that refuses the deploy as this one does.
            if missing.is_none() && n.id.starts_with("CORE/") && r.tag(n.id) != "PASS" {
                bad.push("want PASS".to_string());
            }
            if !bad.is_empty() {
                let got = format!("{} {}", r.tag(n.id), r.detail(n.id));
                wrong.push(format!("{} without {missing:?}: {got}\n    {}", n.id, bad.join("; ")));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn setup_leaves_out_calls_without_composition_and_stays_fatal_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let (demo, wc) = (dummy_fixture(dir.path(), "demo.wasm"), dummy_fixture(dir.path(), "wc.wasm"));
    let env = [
        ("RESTACT_FIX_DEMO", demo.as_str()),
        ("RESTACT_FIX_WC", wc.as_str()),
        ("RESTACT_CONFORMANCE_ONLY", "CORE/DISC-03"),
    ];
    for composition in [true, false] {
        let seen: Seen = Arc::default();
        let (log, mut doc) = (seen.clone(), discovery_doc(json!([])));
        if composition {
            doc["service"]["features"] = json!(["composition"]);
        }
        let srv = serve(move |req: &Req| match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => {
                log.lock().unwrap().push(stub::percent_decode(&req.target));
                if req.query("calls").is_some() {
                    Reply::json(501, json!({"title": "unsupported", "restact_code": "unsupported-feature"}))
                } else {
                    Reply::json(201, json!({}))
                }
            }
            _ => Reply::json(404, json!({"title": "not found"})),
        });
        let r = run_conformance(&srv.base, &env);
        if composition {
            assert_eq!(r.code, Some(2), "an advertised feature refused is fatal: {}", r.dump());
            assert!(r.stderr.contains("fatal") && r.stderr.contains("calls="), "{}", r.dump());
            assert!(seen_has(&seen, "calls="), "{}", seen_dump(&seen));
            continue;
        }
        assert_eq!(r.tag("CORE/DISC-03"), "PASS", "setup must complete without composition: {}", r.dump());
        assert!(!seen_has(&seen, "calls="), "{}", seen_dump(&seen));
        let deployed: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|t| t.split("verb=").nth(1))
            .map(|q| q.split('&').next().unwrap_or("").to_string())
            .collect();
        let chain = (0..9).map(|i| format!("conf:c{i}"));
        for route in ["conf:run", "conf:other", "conf:loop", "conf:fan"].map(String::from).into_iter().chain(chain) {
            assert!(deployed.contains(&route), "{route} was not deployed: {deployed:?}");
        }
    }
}

/// How a server under OPT/HTTPV-DEPLOY-PARAMS departs from the deployment rules.
#[derive(Clone, Copy, PartialEq, Debug)]
enum ParamFault {
    None,
    /// Accepts `redirects` on an accessor name.
    AccessorRedirects,
    /// Lists only the first media type in discovery.
    OneProduces,
    /// Accepts an HTTP verb that declares a call to an action.
    HttpCalls,
}

fn http_params_server(composition: bool, fault: ParamFault, seen: Seen) -> stub::Stub {
    let mut features = vec!["verb-http-handler"];
    if composition {
        features.push("composition");
    }
    let verbs: Mutex<Vec<Value>> = Mutex::default();
    // The first rule a deploy breaks: status, code and detail.
    let broken = move |req: &Req| -> Option<(u16, &'static str, String)> {
        let q = |k: &str| req.query(k).filter(|v| !v.is_empty());
        let bad = |why: String| Some((400, "invalid-input", why));
        let http = q("http").as_deref() == Some("true");
        if let Some(p) = ["request_headers", "http_produces", "redirects"].into_iter().find(|p| !http && q(p).is_some())
        {
            return bad(format!("{p} needs http=true"));
        }
        if let Some(v) = q("redirects").filter(|v| v != "none") {
            let accessor = q("verb").is_some_and(|v| v.ends_with(":get")) && fault != ParamFault::AccessorRedirects;
            if v != "same-origin" || accessor {
                return bad("redirects is not allowed here".to_string());
            }
        }
        if let Some(v) = q("http_produces") {
            let refused = |t: &str| {
                t.starts_with("application/problem+") || t == "text/event-stream" || t.contains(char::is_control)
            };
            if v.split(',').count() > 16 || v.split(',').any(refused) {
                return bad("http_produces is not a valid list".to_string());
            }
        }
        if let Some(v) = q("request_headers") {
            return bad(format!("request_headers: {v} is not in this server's request-header allowlist"));
        }
        if q("calls").is_some() && !composition {
            return Some((501, "unsupported-feature", "calls".to_string()));
        }
        if q("calls").is_some() && fault != ParamFault::HttpCalls {
            return Some((400, "invalid-call-graph", "an HTTP verb calls an action".to_string()));
        }
        None
    };
    serve(move |req: &Req| {
        seen.lock().unwrap().push(req.target.clone());
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => {
                let mut doc = discovery_doc(json!(*verbs.lock().unwrap()));
                doc["service"]["features"] = json!(features);
                Reply::json(200, doc)
            }
            ("POST", "/act/modules") => {
                if let Some((status, code, detail)) = broken(req) {
                    return Reply::json(status, json!({"title": "refused", "restact_code": code, "detail": detail}));
                }
                let first = req.query("produces").unwrap_or_else(|| "text/plain".to_string());
                let more = req.query("http_produces").unwrap_or_default();
                let mut produces = vec![first];
                if fault != ParamFault::OneProduces {
                    produces.extend(more.split(',').filter(|t| !t.is_empty()).map(String::from));
                }
                let route = req.query("verb").unwrap_or_default();
                verbs.lock().unwrap().push(json!({"route": route, "verb": {"httpVerb": {"produces": produces}}}));
                Reply::json(201, json!({}))
            }
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

#[test]
fn http_deploy_params_drops_only_its_calls_leg_without_composition() {
    const ID: &str = "OPT/HTTPV-DEPLOY-PARAMS";
    let dir = tempfile::tempdir().unwrap();
    let http = dummy_fixture(dir.path(), "http.wasm");
    let cases = [
        (true, ParamFault::None, "PASS", ""),
        (true, ParamFault::HttpCalls, "FAIL", "declaring a call to an action"),
        (true, ParamFault::AccessorRedirects, "FAIL", "redirects on an accessor name"),
        (true, ParamFault::OneProduces, "FAIL", "httpVerb.produces"),
        (false, ParamFault::None, "PASS", "'composition' is not advertised"),
        (false, ParamFault::AccessorRedirects, "FAIL", "redirects on an accessor name"),
        (false, ParamFault::OneProduces, "FAIL", "httpVerb.produces"),
    ];
    let mut wrong = Vec::new();
    for (composition, fault, want, needle) in cases {
        let seen: Seen = Arc::default();
        let srv = http_params_server(composition, fault, seen.clone());
        let r = compose_run_with(&srv, ID, &[("RESTACT_FIX_HTTP", http.as_str())]);
        if r.tag(ID) != want || !r.detail(ID).contains(needle) || seen_has(&seen, "calls=") != composition {
            wrong.push(format!(
                "composition={composition} {fault:?}: want {want} naming {needle:?}, calls= sent = {composition}; got {} {}, calls= sent = {}",
                r.tag(ID),
                r.detail(ID),
                seen_has(&seen, "calls=")
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ---- OPT/WSCOPE-400-ADDRESSABLE decodes a member once ---------------------------------------------

/// Decodes a scope member once, then refuses one no client can address, except `flipped`, which it judges the other way.
fn addressable_server(flipped: Option<&'static str>, scopes: Seen) -> stub::Stub {
    let mut doc = discovery_doc(json!([]));
    doc["service"]["features"] = json!(["invocation-write-scope"]);
    let objects: Mutex<std::collections::HashSet<String>> = Mutex::default();
    let refuses = move |member: &str| {
        let path = stub::percent_decode(member);
        let bad = path.contains(':')
            || path.split('/').any(|s| matches!(s, "" | "." | ".." | "*") || s.starts_with('{') && s.ends_with('}'));
        bad != (flipped == Some(member))
    };
    serve(move |req: &Req| {
        let path = stub::percent_decode(req.path());
        if let Some(value) = req.header("restact-write-scope") {
            scopes.lock().unwrap().push(value.to_string());
            if value.split(',').any(|m| refuses(m.trim().trim_matches('"'))) {
                return Reply::json(400, json!({"title": "bad request", "restact_code": "invalid-input"}));
            }
        }
        let object = path.strip_prefix("/act/").unwrap_or_default().to_string();
        match (req.method.as_str(), path.as_str()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("POST", "/act/ws400:act") => {
                // `setat <path> k v`
                let input = String::from_utf8_lossy(&req.body).into_owned();
                objects.lock().unwrap().insert(input.split(' ').nth(1).unwrap_or_default().to_string());
                Reply::json(200, json!("ok"))
            }
            ("PUT", _) => {
                objects.lock().unwrap().insert(object);
                Reply::empty(204)
            }
            ("DELETE", _) if objects.lock().unwrap().remove(&object) => Reply::empty(204),
            ("GET", _) if objects.lock().unwrap().contains(&object) => Reply::json(200, json!({"k": "v"})),
            _ => Reply::json(404, json!({"title": "not found", "restact_code": "not-found"})),
        }
    })
}

#[test]
fn wscope_addressable_decodes_each_member_exactly_once() {
    const ID: &str = "OPT/WSCOPE-400-ADDRESSABLE";
    const MEMBERS: [&str; 4] = ["ws400/%2A", "ws400/%2a", "ws400/%7Bid%7D", "ws400/%252A"];
    let mut wrong = Vec::new();
    for flipped in std::iter::once(None).chain(MEMBERS.map(Some)) {
        let scopes: Seen = Arc::default();
        let srv = addressable_server(flipped, scopes.clone());
        let r = wscope_run(&srv, ID);
        let (want, needle) = flipped.map_or(("PASS", ""), |m| ("FAIL", m));
        if r.tag(ID) != want || !r.detail(ID).contains(needle) {
            wrong.push(format!(
                "misjudged {flipped:?}: want {want} naming {needle:?}, got {} {}",
                r.tag(ID),
                r.detail(ID)
            ));
        }
        if flipped.is_none() {
            wrong.extend(MEMBERS.iter().filter(|m| !seen_has(&scopes, m)).map(|m| format!("never sent {m}")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ---- schedules a failing delegated-schedule check registered ---------------------------------------

/// What the delegated-schedule stub holds: `(id, principal)` per live registration, the targets ever scheduled, and
/// whether the delegated token still works.
#[derive(Default)]
struct Schedules {
    live: Vec<(String, &'static str)>,
    registered: Vec<String>,
    delegated: bool,
    /// Grant POSTs still to answer `429`, with the `Retry-After` seconds they carry.
    throttle: u32,
    retry_after: &'static str,
    grant_posts: Vec<std::time::Instant>,
    /// Grant PATCHes still to answer `429`.
    patch_throttle: u32,
    grant_patches: Vec<std::time::Instant>,
}

/// Whether `path` is a firing counter of the delegated-schedule checks, whatever run id its name carries.
fn is_counter(path: &str) -> bool {
    !path.contains(':') && ["/act/dgrgs", "/act/dgrgb", "/act/dgds"].iter().any(|base| path.starts_with(base))
}

/// The delegated-schedule checks up to their first grant PATCH, which answers `500`. A registration is deleted only by
/// its own principal, and the delegated token stops with its grant.
fn schedule_server(state: Arc<Mutex<Schedules>>) -> stub::Stub {
    let doc = compose_doc(false, &["schedules", "verb-subscriptions", "runs-as-owner"]);
    let no_store = |r: Reply| r.with_header("cache-control", "no-store");
    serve(move |req: &Req| {
        let mut st = state.lock().unwrap();
        let who = match req.header("authorization") {
            Some("Bearer own-tok") => "owner",
            Some("Bearer dtok") if st.delegated => "owner",
            Some("Bearer bob-tok") => "bob",
            _ => "",
        };
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("POST", "/act/subscriptions") => {
                st.live.push(("sub1".into(), who));
                Reply::json(201, json!({"id": "sub1"}))
            }
            ("POST", "/act/tokens/grants") => {
                st.grant_posts.push(std::time::Instant::now());
                if st.throttle > 0 {
                    st.throttle -= 1;
                    let body = json!({"title": "too many requests", "restact_code": "quota"});
                    return no_store(Reply::json(429, body).with_header("retry-after", st.retry_after));
                }
                no_store(Reply::json(201, json!({"id": "g1"})))
            }
            ("POST", "/act/tokens/exchange") => {
                st.delegated = true;
                Reply::json(200, json!({"access_token": "dtok"}))
            }
            ("PATCH", "/act/tokens/grants/g1") => {
                st.grant_patches.push(std::time::Instant::now());
                if st.patch_throttle > 0 {
                    st.patch_throttle -= 1;
                    let body = json!({"title": "too many requests", "restact_code": "quota"});
                    return no_store(Reply::json(429, body).with_header("retry-after", st.retry_after));
                }
                no_store(Reply::json(500, json!({"title": "boom"})))
            }
            ("DELETE", "/act/tokens/grants/g1") => {
                st.delegated = false;
                no_store(Reply::empty(204))
            }
            ("POST", "/act/schedules") => {
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                if body["intervalSeconds"] == 1 {
                    let detail = "intervalSeconds=1 is below the server floor 2";
                    return Reply::json(400, json!({"title": "bad request", "detail": detail}));
                }
                let target = body["target"].as_str().unwrap_or_default().to_string();
                let id = target.replace(':', "-");
                st.registered.push(target);
                st.live.push((id.clone(), who));
                Reply::located(201, &format!("/act/schedules/{id}"), json!({"id": id}))
            }
            ("DELETE", p) if p.starts_with("/act/schedules/") || p.starts_with("/act/subscriptions/") => {
                let id = p.rsplit('/').next().unwrap_or_default();
                let before = st.live.len();
                st.live.retain(|(live, owner)| live != id || *owner != who);
                Reply::empty(if st.live.len() < before { 204 } else { 404 })
            }
            ("PUT", _) => Reply::empty(204),
            ("GET", p) if is_counter(p) => Reply::json(200, json!({"n": "1"})),
            _ => Reply::json(404, json!({"title": "not found"})),
        }
    })
}

#[test]
fn failing_delegated_schedule_checks_remove_their_schedules() {
    let mut wrong = Vec::new();
    for (id, base, verb) in
        [("AUTHZ/DELEG-REGISTRATION", "dgrgs", ":tick"), ("AUTHZ/DELEG-ELEVATED-DOOR-SCHEDULE", "dgds", ":act")]
    {
        let state: Arc<Mutex<Schedules>> = Arc::default();
        let srv = schedule_server(state.clone());
        let own = [("RESTACT_TOKEN_DELEG_REG", "own-tok"), ("RESTACT_TOKEN_DELEG_DOOR", "own-tok")];
        let r = compose_run_with(&srv, id, &own);
        // The refused PATCH is what stops the check, after it registered the schedule.
        assert_eq!(r.tag(id), "FAIL", "{}", r.dump());
        assert!(r.detail(id).contains("500"), "{id} stopped elsewhere: {}", r.dump());
        let st = state.lock().unwrap();
        let scheduled = matches!(&st.registered[..], [t] if t.starts_with(base) && t.ends_with(verb));
        assert!(scheduled, "{id} scheduled {:?}: {}", st.registered, r.dump());
        if !st.live.is_empty() {
            wrong.push(format!("{id} left {:?} registered", st.live));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ---- subscriptions and grants the other checks create -----------------------------------------------

/// Every subscription and grant created, and those not yet deleted, as `(item path, creator's credential)`.
#[derive(Default)]
struct Leftovers {
    created: Vec<(String, String)>,
    live: Vec<(String, String)>,
}

impl Leftovers {
    fn create(&mut self, collection: &str, auth: &str) -> String {
        let id = format!("id{}", self.created.len() + 1);
        let entry = (format!("{collection}/{id}"), auth.to_string());
        self.created.push(entry.clone());
        self.live.push(entry);
        id
    }
}

/// A server that passes the subscription and grant checks, except that the `groups` token can read a grant that is not
/// its own, so `AUTHZ/DELEG-GRANT-NOT-YOURS` fails with its grant made. Only the creator may delete.
fn leftover_server(state: Arc<Mutex<Leftovers>>) -> stub::Stub {
    let doc = compose_doc(false, &["verb-subscriptions"]);
    let regranted = std::sync::atomic::AtomicBool::new(false);
    let no_store = |r: Reply| r.with_header("cache-control", "no-store");
    serve(move |req: &Req| {
        use std::sync::atomic::Ordering::SeqCst;
        let auth = req.header("authorization").unwrap_or_default().to_string();
        let path = stub::percent_decode(req.path());
        let body = String::from_utf8_lossy(&req.body).into_owned();
        let problem = |status, code: &str| Reply::json(status, json!({"title": "refused", "restact_code": code}));
        let mut st = state.lock().unwrap();
        match (req.method.as_str(), path.as_str()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("POST", "/act/subscriptions") => {
                let hidden = auth == "Bearer bob-tok" && ["secret", "absent"].iter().any(|t| body.contains(t));
                if hidden {
                    problem(404, "not-found")
                } else {
                    let id = st.create("/act/subscriptions", &auth);
                    Reply::json(201, json!({"id": id}))
                }
            }
            ("POST", "/act/tokens/grants") if body.contains("prefixes") => no_store(problem(400, "invalid-input")),
            ("POST", "/act/tokens/grants") => {
                let id = st.create("/act/tokens/grants", &auth);
                no_store(Reply::json(201, json!({"id": id})))
            }
            ("PATCH", p) if p.starts_with("/act/tokens/grants/") => no_store(problem(400, "invalid-input")),
            ("GET", "/act/tokens/grants") => {
                let grants: Vec<Value> = st
                    .live
                    .iter()
                    .filter_map(|(p, _)| p.strip_prefix("/act/tokens/grants/"))
                    .map(|id| json!({"id": id}))
                    .collect();
                no_store(Reply::json(200, json!({"grants": grants})))
            }
            ("GET", p) if p.starts_with("/act/tokens/grants/") => {
                no_store(Reply::json(200, json!({"label": "keep", "read_only": true})))
            }
            ("DELETE", p) if p.starts_with("/act/subscriptions/") || p.starts_with("/act/tokens/grants/") => {
                let before = st.live.len();
                st.live.retain(|(item, owner)| item != p || *owner != auth);
                let status = if st.live.len() < before { 204 } else { 404 };
                no_store(Reply::empty(status))
            }
            ("PUT", p) if p.starts_with("/act/confrg/rv") => {
                regranted.store(body.contains(r#""v":"3""#), SeqCst);
                Reply::empty(204)
            }
            ("PUT", _) => Reply::empty(204),
            ("DELETE", _) => Reply::empty(204),
            ("GET", p) if p.starts_with("/act/confrgr") => {
                Reply::json(200, json!({"n": if regranted.load(SeqCst) { "2" } else { "1" }}))
            }
            ("GET", p) if p.starts_with("/act/confrgd1") => Reply::json(200, json!({"saw": "yes"})),
            ("GET", p) if p.starts_with("/act/confsub") => Reply::json(200, json!({"fired": "yes"})),
            _ => problem(404, "not-found"),
        }
    })
}

#[test]
fn leftover_registrations_and_grants_are_deleted() {
    // (check, verdict against this server, subscriptions or grants it creates)
    let cases = [
        ("AUTHZ/SUBREG-HIDDEN", "PASS", 1),
        ("REG/SUBSCRIPTION-FIRES", "PASS", 1),
        ("AUTHZ/SUBDELIVER-REVOKE", "PASS", 1),
        ("AUTHZ/SUBDELIVER-DELETE", "PASS", 2),
        ("AUTHZ/DELEG-GRANT-NOT-YOURS", "FAIL", 1),
        ("AUTHZ/DELEG-PREFIXES-REFUSED", "PASS", 1),
    ];
    let mut wrong = Vec::new();
    for (id, want, creates) in cases {
        let state: Arc<Mutex<Leftovers>> = Arc::default();
        let srv = leftover_server(state.clone());
        let env = [("RESTACT_CONFORMANCE_TOKEN", "conf-tok"), ("RESTACT_TOKEN_GROUPS", "groups-tok")];
        let r = compose_run_with(&srv, id, &env);
        assert_eq!(r.tag(id), want, "{}", r.dump());
        let st = state.lock().unwrap();
        assert_eq!(st.created.len(), creates, "{id}: {}", r.dump());
        if !st.live.is_empty() {
            let left: Vec<&str> = st.live.iter().map(|(item, _)| item.as_str()).collect();
            wrong.push(format!("{id} ({want}) left {left:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A delegation check against a server that throttles its grant writes; the PATCH that follows the grant answers `500`.
fn throttled_grant(throttle: u32, retry_after: &'static str) -> (stub::Report, Vec<std::time::Instant>) {
    let state = Arc::new(Mutex::new(Schedules { throttle, retry_after, ..Schedules::default() }));
    let srv = schedule_server(state.clone());
    let own = [("RESTACT_TOKEN_DELEG_REG", "own-tok")];
    let rep = compose_run_with(&srv, "AUTHZ/DELEG-REGISTRATION", &own);
    let posts = state.lock().unwrap().grant_posts.clone();
    (rep, posts)
}

#[test]
fn a_throttled_grant_is_retried_after_the_advertised_wait() {
    let (rep, posts) = throttled_grant(1, "2");
    let detail = rep.detail("AUTHZ/DELEG-REGISTRATION");
    assert!(detail.contains("500") && !detail.contains("429"), "the check stopped at the throttle: {}", rep.dump());
    assert_eq!(posts.len(), 2, "{}", rep.dump());
    let waited = posts[1].duration_since(posts[0]);
    assert!(waited >= std::time::Duration::from_secs(2), "retried after {waited:?}: {}", rep.dump());
}

/// The same checks against a server that throttles the grant's PATCH.
fn throttled_patch(patch_throttle: u32) -> (stub::Report, Vec<std::time::Instant>) {
    let state = Arc::new(Mutex::new(Schedules { patch_throttle, retry_after: "1", ..Schedules::default() }));
    let srv = schedule_server(state.clone());
    let own = [("RESTACT_TOKEN_DELEG_REG", "own-tok")];
    let rep = compose_run_with(&srv, "AUTHZ/DELEG-REGISTRATION", &own);
    let patches = state.lock().unwrap().grant_patches.clone();
    (rep, patches)
}

#[test]
fn a_throttled_grant_patch_is_retried_after_the_advertised_wait() {
    let (rep, patches) = throttled_patch(1);
    let detail = rep.detail("AUTHZ/DELEG-REGISTRATION");
    assert!(detail.contains("500") && !detail.contains("429"), "the check stopped at the throttle: {}", rep.dump());
    assert_eq!(patches.len(), 2, "{}", rep.dump());
    let waited = patches[1].duration_since(patches[0]);
    assert!(waited >= std::time::Duration::from_secs(1), "retried after {waited:?}: {}", rep.dump());

    let (rep, patches) = throttled_patch(u32::MAX);
    assert_eq!(rep.tag("AUTHZ/DELEG-REGISTRATION"), "FAIL", "{}", rep.dump());
    assert!(rep.detail("AUTHZ/DELEG-REGISTRATION").contains("429"), "{}", rep.dump());
    assert_eq!(patches.len(), 4, "one try and three retries: {}", rep.dump());
}

#[test]
fn a_grant_that_stays_throttled_fails_after_a_bounded_wait() {
    let started = std::time::Instant::now();
    let (rep, posts) = throttled_grant(u32::MAX, "1");
    assert_eq!(rep.tag("AUTHZ/DELEG-REGISTRATION"), "FAIL", "{}", rep.dump());
    assert!(rep.detail("AUTHZ/DELEG-REGISTRATION").contains("429"), "{}", rep.dump());
    assert!(posts.len() >= 2, "the runner never retried: {}", rep.dump());
    assert!(started.elapsed() < std::time::Duration::from_secs(150), "{:?}: {}", started.elapsed(), rep.dump());

    // A wait longer than the grant window is not slept through.
    let started = std::time::Instant::now();
    let (rep, _) = throttled_grant(u32::MAX, "3600");
    assert_eq!(rep.tag("AUTHZ/DELEG-REGISTRATION"), "FAIL", "{}", rep.dump());
    assert!(started.elapsed() < std::time::Duration::from_secs(90), "{:?}", started.elapsed());
}

/// A server can measure scripts without measuring Wasm (restact-js#1148). Zero is a valid count.
#[test]
fn compute_uses_the_measurable_tier_and_accepts_zero() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = with_all_fixtures(dir.path());
    let mut env = as_env(&fixtures);
    env.extend([
        ("RESTACT_TOKEN_ALICE", "alice"),
        ("RESTACT_TOKEN_BOB", "bob"),
        ("RESTACT_CONFORMANCE_ONLY", "OPT/COMPUTE"),
    ]);
    for js in [true, false] {
        let mut doc = discovery_doc(json!([]));
        doc["service"]["features"] = json!(["source-languages", "composition", "invocation-compute-units"]);
        doc["service"]["acceptedSourceLanguages"] =
            if js { json!(["text/javascript"]) } else { json!(["text/x-python"]) };
        let srv = serve(move |req| {
            match req.path() {
                "/.well-known/restact" => return Reply::json(200, doc.clone()),
                "/act/modules" => {
                    let ty = if js { "text/javascript" } else { "application/wasm" };
                    return Reply::empty(if req.header("content-type") == Some(ty) { 201 } else { 415 });
                }
                path if path.starts_with("/act/meter") => {}
                _ => return Reply::empty(404),
            }
            if req.header("if-match").is_some() {
                return Reply::empty(412);
            }
            let code = if req.header("if-none-match").is_some() { 304 } else { 200 };
            let reply = Reply::json(code, json!("other")).with_header("etag", "\"tag\"");
            let asks = matches!(req.header("prefer"), Some("restact-compute-units" | "wait=1, RESTACT-COMPUTE-UNITS"));
            if asks && req.header("authorization") == Some("Bearer alice") && !req.body.ends_with(b"other") {
                reply.with_header("restact-compute-units", "0").with_header("cache-control", "no-store")
            } else {
                reply
            }
        });
        let report = run_conformance(&srv.base, &env);
        for id in ["OPT/COMPUTE", "OPT/COMPUTE-TREE"] {
            assert_eq!(report.tag(id), "PASS", "js={js} {id}: {}", report.dump());
        }
    }
}
