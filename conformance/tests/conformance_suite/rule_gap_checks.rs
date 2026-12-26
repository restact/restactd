//! Checks for stated rules, each run against a stub that keeps the rule and against stubs that differ from it in one
//! fault.

use crate::stub::{self, dummy_fixture, run_conformance, serve, Reply, Req};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const METH: &str = "CORE/METH-09";
const LIST: &str = "OPT/OBJLIST-PREFIX-02";
const QUERY: &str = "OPT/OBJQUERY-PREFIX-02";
const CONNECTORS: &str = "OPT/SECRETS-LISTS-CONNECTORS";
const VERIFIERS: &str = "OPT/SECRETS-LISTS-VERIFIERS";
const MCP: &str = "OPT/MCP-RESULT-UNDECLARED";
const MOUNT: &str = "ws/1/secrets/conf";

/// The runner over `only`, with no setup and two signed-in subjects. `extra` sets further variables.
fn run(srv: &stub::Stub, only: &str, extra: &[(&str, &str)]) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let wc = dummy_fixture(dir.path(), "wc.wasm");
    let mut env = vec![
        ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
        ("RESTACT_CONFORMANCE_ONLY", only),
        ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
        ("RESTACT_TOKEN_ALICE", "alice-tok"),
        ("RESTACT_TOKEN_BOB", "bob-tok"),
        ("RESTACT_FIX_WC", wc.as_str()),
    ];
    env.extend_from_slice(extra);
    run_conformance(&srv.base, &env)
}

#[track_caller]
fn assert_pass(rep: &stub::Report, id: &str, mode: &str) {
    assert_eq!(rep.tag(id), "PASS", "{mode}: {}", rep.dump());
}

#[track_caller]
fn assert_fail(rep: &stub::Report, id: &str, words: &str, mode: &str) {
    assert_eq!(rep.tag(id), "FAIL", "{mode}: {}", rep.dump());
    assert!(rep.detail(id).contains(words), "{mode}: the detail must say '{words}': {}", rep.dump());
}

#[track_caller]
fn assert_skip(rep: &stub::Report, id: &str, words: &str) {
    assert_eq!(rep.tag(id), "SKIP", "{}", rep.dump());
    assert!(rep.detail(id).contains(words), "the skip must say '{words}': {}", rep.dump());
}

fn doc(features: &[&str], verbs: Vec<Value>) -> Value {
    let mut service = json!({"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
        "features": features});
    if features.contains(&"source-languages") {
        service["acceptedSourceLanguages"] = json!(["text/javascript"]);
    }
    json!({"service": service, "verbs": verbs})
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": "refused", "status": status, "restact_code": code}))
    }
}

// ---- other methods on a verb address -----------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Method {
    Compliant,
    /// Advertises `verb-not-deployed` and answers that code where no verb is.
    AbsentCode,
    RunsPut,
    WrongCode,
    NoAllow,
    AbsentIs405,
    UnadvertisedAbsentCode,
    /// Refuses a `PUT` and stores its content as the verb anyway.
    Replaces,
    /// Refuses a `DELETE` of the action and removes it anyway.
    Removes,
}

fn method_stub(mode: Method) -> stub::Stub {
    let replaced = Mutex::new(false);
    let removed = Mutex::new(false);
    serve(move |req: &Req| {
        if req.path() == "/.well-known/restact" {
            let features: &[&str] = if mode == Method::AbsentCode { &["verb-not-deployed"] } else { &[] };
            return Reply::json(200, doc(features, vec![]));
        }
        let allow = |r: Reply| if mode == Method::NoAllow { r } else { r.with_header("allow", "GET, OPTIONS") };
        match (req.method.as_str(), req.path()) {
            ("GET", "/act/conf:wc") => {
                Reply::json(200, json!(if *replaced.lock().unwrap() { "replaced" } else { "3" }))
            }
            ("POST", "/act/conf:run") if *removed.lock().unwrap() => problem(404, "not-found"),
            ("POST", "/act/conf:run") => Reply::json(200, json!("hi")),
            (_, "/act/no:such") => match mode {
                Method::AbsentIs405 => allow(problem(405, "method-not-allowed")),
                Method::AbsentCode | Method::UnadvertisedAbsentCode => problem(404, "verb-not-deployed"),
                _ => problem(404, "not-found"),
            },
            ("PUT", "/act/conf:wc") if mode == Method::RunsPut => Reply::json(200, json!("ran")),
            (method, "/act/conf:wc" | "/act/conf:run") => {
                if method == "PUT" && mode == Method::Replaces {
                    *replaced.lock().unwrap() = true;
                }
                if method == "DELETE" && req.path() == "/act/conf:run" && mode == Method::Removes {
                    *removed.lock().unwrap() = true;
                }
                let code = if mode == Method::WrongCode { "invalid-input" } else { "method-not-allowed" };
                allow(problem(405, code))
            }
            _ => problem(404, "not-found"),
        }
    })
}

#[test]
fn other_methods_on_a_verb_address() {
    for mode in [Method::Compliant, Method::AbsentCode] {
        assert_pass(&run(&method_stub(mode), METH, &[]), METH, &format!("{mode:?}"));
    }
    for (mode, words) in [
        (Method::RunsPut, "PUT /act/conf:wc"),
        (Method::WrongCode, "wanted restact_code 'method-not-allowed'"),
        (Method::NoAllow, "without an Allow header"),
        (Method::AbsentIs405, "where no verb is"),
        (Method::UnadvertisedAbsentCode, "wanted restact_code 'not-found'"),
        (Method::Replaces, "conf:wc after the refusals"),
        (Method::Removes, "conf:run after the refusals"),
    ] {
        assert_fail(&run(&method_stub(mode), METH, &[]), METH, words, &format!("{mode:?}"));
    }
}

// ---- a long prefix -----------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Prefix {
    Compliant,
    /// Refuses a prefix longer than its path limit.
    Refuses,
    /// Drops a prefix longer than its path limit and answers everything.
    Ignores,
    /// The long prefix answers no rows under the same cursor every time.
    Cursor,
    /// Stops at its examination bound once: an empty page with a cursor, then the last page.
    Bounded,
    /// As `Bounded`, with a row on the last page.
    BoundedThenRow,
    /// Examines no more objects than its bound in one query, whatever the prefix.
    TooMany,
    /// Refuses only a long prefix, with the code of an examination bound.
    LongUnsupported,
    /// Throttles the listing of a long prefix.
    Throttles,
    /// The short prefix lists nothing either.
    ListsNothing,
}

fn prefix_stub(mode: Prefix) -> stub::Stub {
    serve(move |req: &Req| {
        if req.path() == "/.well-known/restact" {
            let features = ["object-listing", "object-listing-prefix", "verb-object-query", "source-languages"];
            return Reply::json(200, doc(&features, vec![]));
        }
        let mut resumed = false;
        let (stored, prefix) = match (req.method.as_str(), req.path()) {
            ("GET", "/act") => ("confpfxl/1", req.query("prefix").unwrap_or_default()),
            ("GET", "/act/confqpfxltool:q") => {
                let input: Value = serde_json::from_str(&req.query("input").unwrap()).unwrap();
                resumed = input["cursor"] == json!({"orderValue": "t", "path": ""});
                ("confqpfxl/1", input["prefix"].as_str().unwrap().to_string())
            }
            ("PUT", _) => return Reply::empty(204),
            ("POST", "/act/modules") => return Reply::json(201, json!({})),
            _ => return problem(404, "not-found"),
        };
        let long = prefix.len() > 1024;
        if long && mode == Prefix::Refuses {
            return problem(400, "invalid-input");
        }
        if long && mode == Prefix::Throttles {
            return problem(429, "quota").with_header("retry-after", "0");
        }
        let none = !stored.starts_with(&prefix);
        let shown = match mode {
            Prefix::ListsNothing => false,
            Prefix::Ignores if long => true,
            Prefix::BoundedThenRow if long => resumed,
            _ => stored.starts_with(&prefix),
        };
        let rows: Vec<Value> = shown.then(|| json!({"path": stored})).into_iter().collect();
        if req.path() == "/act" {
            Reply::json(200, json!({"objects": rows}))
        } else if (none && mode == Prefix::TooMany) || (long && mode == Prefix::LongUnsupported) {
            problem(501, "unsupported-feature")
        } else {
            let more = match mode {
                Prefix::Cursor => long,
                Prefix::Bounded | Prefix::BoundedThenRow => long && !resumed,
                _ => false,
            };
            let cursor = more.then(|| json!({"orderValue": "t", "path": ""}));
            Reply::json(200, json!({"objects": rows, "cursor": cursor}))
        }
    })
}

#[test]
fn a_long_prefix() {
    for id in [LIST, QUERY] {
        assert_pass(&run(&prefix_stub(Prefix::Compliant), id, &[]), id, "compliant");
        assert_fail(&run(&prefix_stub(Prefix::ListsNothing), id, &[]), id, "control", "lists nothing");
        assert_fail(&run(&prefix_stub(Prefix::Ignores), id, &[]), id, "-byte prefix", "ignores");
        let rep = run(&prefix_stub(Prefix::Refuses), id, &[]);
        assert_fail(&rep, id, "-byte prefix", "refuses");
        assert!(!rep.detail(id).contains(&"abcdefghijklmnopqrstuvwxyz012/".repeat(2)), "{}", rep.dump());
    }
    assert_fail(&run(&prefix_stub(Prefix::Cursor), QUERY, &[]), QUERY, "does not advance", "cursor");
    assert_pass(&run(&prefix_stub(Prefix::Bounded), QUERY, &[]), QUERY, "bounded");
    assert_fail(&run(&prefix_stub(Prefix::BoundedThenRow), QUERY, &[]), QUERY, "no rows", "bounded, then a row");
    assert_skip(&run(&prefix_stub(Prefix::TooMany), QUERY, &[]), QUERY, "does not examine");
    let rep = run(&prefix_stub(Prefix::LongUnsupported), QUERY, &[]);
    assert_fail(&rep, QUERY, "where a short one", "long refused as unsupported");
    let rep = run(&prefix_stub(Prefix::Throttles), LIST, &[]);
    assert_skip(&rep, LIST, "throttled");
    assert!(!rep.detail(LIST).contains("abcdefghijklmnopqrstuvwxyz012/"), "{}", rep.dump());
}

// ---- the lists of a secret reference -----------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Lists {
    Compliant,
    ShowsDefault,
    ShowsInherited,
    HidesStored,
    /// No default shows for any property.
    NoDefaults,
    /// Nothing is inherited.
    NoInheritance,
    PropsUnexposed,
    /// The folder of the reference already holds an object.
    FolderStored,
    /// A read of the folder fails.
    FolderBroken,
}

/// `verifiers` holds the JSON text of an array of objects with `route` and `owner`.
fn assert_verifiers(v: &Value) {
    let list: Vec<BTreeMap<String, String>> = serde_json::from_str(v.as_str().unwrap()).unwrap();
    assert!(!list.is_empty());
    for entry in list {
        assert_eq!(entry.keys().collect::<Vec<_>>(), ["owner", "route"]);
    }
}

/// Objects and declarations over the secrets mount; `member` is the list the fault is about.
fn lists_stub(
    mode: Lists,
    member: &'static str,
    features: &'static [&'static str],
    log: Arc<Mutex<Vec<String>>>,
) -> stub::Stub {
    let objects: Mutex<BTreeMap<String, Map<String, Value>>> = Mutex::default();
    if mode == Lists::FolderStored {
        let kept = json!({"note": "kept"}).as_object().unwrap().clone();
        objects.lock().unwrap().insert("ws/1/secrets".into(), kept);
    }
    let declared: Mutex<Vec<Value>> = Mutex::default();
    serve(move |req: &Req| {
        log.lock().unwrap().push(format!("{} {}", req.method, req.path()));
        if req.path() == "/.well-known/restact" {
            return Reply::json(200, doc(features, vec![]));
        }
        let path = stub::percent_decode(req.path().strip_prefix("/act/").unwrap_or_default());
        let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
        let mut objects = objects.lock().unwrap();
        let mut declared = declared.lock().unwrap();
        if path.ends_with("/props") {
            return match req.method.as_str() {
                "OPTIONS" if mode == Lists::PropsUnexposed => problem(404, "not-found"),
                "OPTIONS" => Reply::empty(204).with_header("allow", "GET, PUT, OPTIONS"),
                _ => {
                    *declared = body["dataProperties"].as_array().cloned().unwrap_or_default();
                    for d in declared.iter().filter(|d| d["name"] == "verifiers") {
                        assert_verifiers(&d["default"]);
                    }
                    Reply::empty(204)
                }
            };
        }
        match req.method.as_str() {
            "POST" => Reply::json(201, json!({})),
            "DELETE" => {
                objects.remove(&path);
                Reply::empty(204)
            }
            "PUT" => {
                let stored = objects.entry(path).or_default();
                for (k, v) in body.as_object().unwrap() {
                    if k == "verifiers" {
                        assert_verifiers(v);
                    }
                    match v {
                        Value::Null => stored.remove(k),
                        v => stored.insert(k.clone(), v.clone()),
                    };
                }
                Reply::empty(204)
            }
            _ if mode == Lists::FolderBroken && path == "ws/1/secrets" => problem(500, "internal"),
            _ => {
                let Some(own) = objects.get(&path) else { return problem(404, "not-found") };
                let mut shown = own.clone();
                if mode == Lists::HidesStored {
                    shown.remove(member);
                }
                let above = path.rsplit_once('/').and_then(|(folder, _)| objects.get(folder));
                for d in declared.iter() {
                    let name = d["name"].as_str().unwrap().to_string();
                    let listed = name == "connectors" || name == "verifiers";
                    if own.contains_key(&name) {
                        continue;
                    }
                    let inherited = above.and_then(|a| a.get(&name)).filter(|_| mode != Lists::NoInheritance);
                    let value = match inherited {
                        Some(v) => (!listed || mode == Lists::ShowsInherited).then(|| v.clone()),
                        None => (mode != Lists::NoDefaults && (!listed || mode == Lists::ShowsDefault))
                            .then(|| d["default"].clone()),
                    };
                    if let Some(v) = value {
                        shown.insert(name, v);
                    }
                }
                Reply::json(200, Value::Object(shown))
            }
        }
    })
}

const MOUNTED: &[&str] =
    &["secrets-management", "webhook-verification", "data-properties", "property-inheritance", "source-languages"];

#[test]
fn the_lists_of_a_secret_reference() {
    let mount = [("RESTACT_CONFORMANCE_SECRETS_PATH", MOUNT)];
    for (id, member) in [(CONNECTORS, "connectors"), (VERIFIERS, "verifiers")] {
        let go = |mode| {
            let log = Arc::new(Mutex::new(Vec::new()));
            let rep = run(&lists_stub(mode, member, MOUNTED, log.clone()), id, &mount);
            let sent = log.lock().unwrap().clone();
            (rep, sent)
        };
        let (rep, sent) = go(Lists::Compliant);
        assert_pass(&rep, id, "compliant");
        for start in ["DELETE /act/ws/1/secrets/conf-lists-", "DELETE /act/ws/1/secrets/%7Bid%7D:lists"] {
            assert!(sent.iter().any(|l| l.starts_with(start)), "{start} was not sent: {sent:?}");
        }
        assert!(sent.contains(&"DELETE /act/ws/1/secrets".to_string()), "the folder was not removed: {sent:?}");
        for (mode, words) in [
            (Lists::ShowsDefault, format!("shows a declared default as `{member}`")),
            (Lists::ShowsInherited, format!("shows an inherited value as `{member}`")),
            (Lists::HidesStored, format!("does not show the `{member}` it stores")),
            (Lists::NoDefaults, "control: a declared default".into()),
            (Lists::NoInheritance, "control: an inherited value".into()),
        ] {
            let (rep, sent) = go(mode);
            assert_fail(&rep, id, &words, &format!("{mode:?}"));
            // A failed case leaves nothing on the shared mount.
            assert!(sent.iter().any(|l| l.starts_with("DELETE /act/ws/1/secrets/conf-lists-")), "{mode:?}: {sent:?}");
        }
        assert_skip(&go(Lists::PropsUnexposed).0, id, "props");
        assert_fail(&go(Lists::FolderBroken).0, id, "control: GET", "the folder cannot be read");
        let (rep, sent) = go(Lists::FolderStored);
        assert_skip(&rep, id, "already holds an object");
        let wrote = |l: &&String| !l.starts_with("GET ") && l.contains(" /act/ws/1/secrets");
        assert_eq!(sent.iter().find(wrote), None, "the check wrote under a folder in use");
    }
}

/// Advertised features, extra variables, and what the skip says.
type SkipCase<'a> = (&'static [&'static str], &'a [(&'a str, &'a str)], &'static str);

#[test]
fn the_lists_checks_say_what_they_miss() {
    let mount = [("RESTACT_CONFORMANCE_SECRETS_PATH", MOUNT)];
    let cases: [SkipCase; 5] = [
        (
            &["webhook-verification", "data-properties", "property-inheritance", "source-languages"],
            &mount,
            "secrets-management",
        ),
        (
            &["secrets-management", "webhook-verification", "property-inheritance", "source-languages"],
            &mount,
            "data-properties",
        ),
        (
            &["secrets-management", "webhook-verification", "data-properties", "source-languages"],
            &mount,
            "property-inheritance",
        ),
        (
            &["secrets-management", "webhook-verification", "data-properties", "property-inheritance"],
            &mount,
            "JavaScript",
        ),
        (MOUNTED, &[], "RESTACT_CONFORMANCE_SECRETS_PATH"),
    ];
    for (features, env, words) in cases {
        for id in [CONNECTORS, VERIFIERS] {
            let srv = lists_stub(Lists::Compliant, "connectors", features, Arc::default());
            assert_skip(&run(&srv, id, env), id, words);
        }
    }
    let unlisted: &[&str] = &["secrets-management", "data-properties", "property-inheritance", "source-languages"];
    for id in [CONNECTORS, VERIFIERS] {
        let srv = lists_stub(Lists::ShowsDefault, "connectors", unlisted, Arc::default());
        assert_skip(&run(&srv, id, &mount), id, "webhook-verification");
    }
    // Each feature that reads the list is enough by itself.
    for feature in ["mediated-egress", "llm-connector", "webhook-connector", "webhook-verification"] {
        let features = [unlisted, &[feature]].concat().leak();
        let srv = lists_stub(Lists::Compliant, "connectors", features, Arc::default());
        assert_pass(&run(&srv, CONNECTORS, &mount), CONNECTORS, feature);
    }
}

// ---- an MCP result with no declared type -------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
enum Facet {
    Compliant,
    /// Parses the bytes of a verb that declares nothing.
    Sniffs,
    Reformats,
    /// Structures nothing, a declared `application/json` result included.
    NeverStructures,
    OldRevisionsOnly,
    /// A `400` with no content.
    EmptyRefusal,
    /// Answers the control and refuses the verb that declares nothing, with no content.
    RefusesUndeclared,
    /// An ordinary error code whose message names the revision.
    NamesRevision,
    /// The error code for a revision that is not offered, without naming it in words.
    RevisionCode,
    /// A `400` that is not about the revision.
    BadRequest,
    /// A `400` for a revision header that disagrees with the body.
    HeaderMismatch,
    DescriptorDefault,
}

fn mcp_stub(mode: Facet, features: &'static [&'static str]) -> stub::Stub {
    serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => {
            let mut verb = json!({"name": "wc", "kind": "function"});
            if mode == Facet::DescriptorDefault {
                verb["produces"] = json!("application/json");
            }
            Reply::json(200, doc(features, vec![json!({"route": "conf:wc", "verb": verb})]))
        }
        ("POST", "/act/modules") => Reply::json(201, json!({})),
        ("GET", _) => Reply::json(200, json!(3)),
        ("POST", "/mcp") => {
            if mode == Facet::OldRevisionsOnly {
                return Reply {
                    content_type: "text/plain",
                    ..Reply::json(400, json!("Unsupported MCP-Protocol-Version"))
                };
            }
            if mode == Facet::EmptyRefusal {
                return Reply::empty(400);
            }
            let refusal = match mode {
                Facet::RevisionCode => Some((-32022, "Unsupported")),
                Facet::NamesRevision => Some((-32600, "Unsupported version: 2026-07-28")),
                Facet::BadRequest => Some((-32600, "Invalid Request")),
                Facet::HeaderMismatch => Some((-32020, "MCP-Protocol-Version does not match the body")),
                _ => None,
            };
            if let Some((code, message)) = refusal {
                let error = json!({"code": code, "message": message});
                return Reply::json(400, json!({"jsonrpc": "2.0", "id": 1, "error": error}));
            }
            let call: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(req.header("mcp-protocol-version"), Some("2026-07-28"));
            let route = call["params"]["arguments"]["route"].as_str().unwrap();
            let declared = route != "conf:wc";
            if !declared && mode == Facet::RefusesUndeclared {
                return Reply::empty(400);
            }
            let text = if !declared && mode == Facet::Reformats { "3.0" } else { "3" };
            let mut result = json!({"isError": false, "content": [{"type": "text", "text": text}]});
            let structures = if declared { mode != Facet::NeverStructures } else { mode == Facet::Sniffs };
            if structures {
                result["structuredContent"] = json!(3);
            }
            Reply::json(200, json!({"jsonrpc": "2.0", "id": 1, "result": result}))
        }
        _ => Reply::empty(204),
    })
}

#[test]
fn an_mcp_result_with_no_declared_type() {
    const FACET: &[&str] = &["mcp-facet"];
    assert_pass(&run(&mcp_stub(Facet::Compliant, FACET), MCP, &[]), MCP, "compliant");
    for (mode, words) in [
        (Facet::Sniffs, "declares no media type"),
        (Facet::Reformats, "exactly the response's bytes"),
        (Facet::NeverStructures, "control"),
        (Facet::BadRequest, "-32600"),
        (Facet::RefusesUndeclared, "where the control was answered"),
        (Facet::HeaderMismatch, "-32020"),
    ] {
        assert_fail(&run(&mcp_stub(mode, FACET), MCP, &[]), MCP, words, &format!("{mode:?}"));
    }
    for mode in [Facet::OldRevisionsOnly, Facet::EmptyRefusal, Facet::RevisionCode, Facet::NamesRevision] {
        assert_skip(&run(&mcp_stub(mode, FACET), MCP, &[]), MCP, "2026-07-28");
    }
    assert_skip(&run(&mcp_stub(Facet::DescriptorDefault, FACET), MCP, &[]), MCP, "default media type");
    assert_skip(&run(&mcp_stub(Facet::Compliant, &[]), MCP, &[]), MCP, "mcp-facet");
    let missing = [("RESTACT_FIX_WC", "/nonexistent/wc.wasm")];
    assert_skip(&run(&mcp_stub(Facet::Compliant, FACET), MCP, &missing), MCP, "RESTACT_FIX_WC");
}
