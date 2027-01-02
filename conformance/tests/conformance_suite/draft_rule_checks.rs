//! Checks for rules the drafts state, each run against a stub that keeps the rule and against stubs that differ
//! from it in one fault. The `*_stubs_differ_only_in_the_fault` tests prove the stubs without the runner.

use crate::stub::{self, dummy_fixture, run_conformance, run_conformance_args, serve, Reply, Req};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

const ALICE: (&str, &str) = ("authorization", "Bearer alice-tok");
const BOB: (&str, &str) = ("authorization", "Bearer bob-tok");
const COUNTER: &str = include_str!("../../../examples/playground/examples/counter.js");

// ---- harness -----------------------------------------------------------------------------------

fn run_with(srv: &stub::Stub, only: &str, signed_in: bool, args: &[&str]) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("counter.js");
    std::fs::write(&counter, COUNTER).unwrap();
    let owned: Vec<(&str, String)> = vec![
        ("RESTACT_FIX_DEMO", dummy_fixture(dir.path(), "demo.wasm")),
        ("RESTACT_FIX_WC", dummy_fixture(dir.path(), "wc.wasm")),
        ("RESTACT_FIX_NET", dummy_fixture(dir.path(), "net.wasm")),
        ("RESTACT_FIX_COUNTER", counter.to_string_lossy().into_owned()),
        ("RESTACT_CONFORMANCE_NO_SETUP", "1".into()),
        ("RESTACT_CONFORMANCE_ONLY", only.into()),
    ];
    let mut env: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    if signed_in {
        env.extend([
            ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
            ("RESTACT_TOKEN_ALICE", "alice-tok"),
            ("RESTACT_TOKEN_BOB", "bob-tok"),
        ]);
    }
    if args.is_empty() {
        run_conformance(&srv.base, &env)
    } else {
        run_conformance_args(&srv.base, &env, args)
    }
}

fn run(srv: &stub::Stub, only: &str) -> stub::Report {
    run_with(srv, only, true, &[])
}

#[track_caller]
fn assert_skip_names(rep: &stub::Report, id: &str, needle: &str) {
    assert_eq!(rep.tag(id), "SKIP", "{}", rep.dump());
    assert!(rep.detail(id).contains(needle), "the skip must say why ('{needle}'): {}", rep.dump());
}

/// A FAIL whose detail holds one of `words`.
#[track_caller]
fn assert_fail_naming(rep: &stub::Report, id: &str, words: &[&str], mode: &str) {
    assert_eq!(rep.tag(id), "FAIL", "{mode}: {}", rep.dump());
    let detail = rep.detail(id).to_lowercase();
    assert!(
        words.iter().any(|w| detail.contains(&w.to_lowercase())),
        "{mode}: the detail must name the fault (one of {words:?}): {}",
        rep.dump()
    );
}

type Log = Arc<Mutex<Vec<String>>>;

fn logged(log: &Log, method: &str, part: &str) -> bool {
    log.lock().unwrap().iter().any(|l| l.starts_with(&format!("{method} ")) && l.contains(part))
}

/// Whether the object at `…/1` under `prefix` was deleted.
fn removed_object(log: &Log, prefix: &str) -> bool {
    let start = format!("DELETE {prefix}");
    log.lock().unwrap().iter().any(|l| l.starts_with(&start) && l.ends_with("/1"))
}

fn note(log: &Log, req: &Req) {
    log.lock().unwrap().push(format!("{} {}", req.method, req.target));
}

fn features_doc(features: &[&str], verbs: Vec<Value>) -> Value {
    json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
        "features": features}, "verbs": verbs})
}

fn entry(route: &str, kind: &str) -> Value {
    json!({"route": route, "verb": {"name": route.rsplit(':').next().unwrap_or(""), "kind": kind}})
}

fn problem(status: u16, code: &str, detail: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": "refused", "status": status, "restact_code": code, "detail": detail}))
    }
}

fn not_found() -> Reply {
    problem(404, "not-found", "no such resource")
}

/// The decoded path below `/act/`.
fn act_path(req: &Req) -> Option<String> {
    req.path().strip_prefix("/act/").map(stub::percent_decode)
}

/// Whether a definition route (`ns/{id}:v`) serves a concrete invocation path.
fn serves(route: &str, path: &str) -> bool {
    let (Some((ro, rv)), Some((po, pv))) = (route.rsplit_once(':'), path.rsplit_once(':')) else { return false };
    let (r, p): (Vec<_>, Vec<_>) = (ro.split('/').collect(), po.split('/').collect());
    rv == pv && r.len() == p.len() && r.iter().zip(&p).all(|(r, p)| *r == "{id}" || r == p)
}

/// The property a script verb writes with `obj.set("<name>", ..)`.
fn written_prop(body: &[u8]) -> Option<String> {
    let src = String::from_utf8_lossy(body);
    let rest = src.split_once("obj.set(\"")?.1;
    Some(rest.split_once('"')?.0.to_string())
}

fn props_options() -> Reply {
    Reply::empty(204).with_header("allow", "GET, HEAD, PUT, OPTIONS")
}

// ---- transcripts -------------------------------------------------------------------------------

type Step<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a str);

fn send(base: &str, (method, target, headers, body): Step) -> (u16, String) {
    let addr = base.strip_prefix("http://").unwrap();
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    let extra: String = headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    let head = format!("{method} {target} HTTP/1.1\r\nhost: {addr}\r\n{extra}content-length: {}\r\n\r\n", body.len());
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out.split_whitespace().nth(1).unwrap().parse().unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let location = head.lines().find(|l| l.starts_with("location:")).unwrap_or("");
    (status, format!("{location} {body}"))
}

/// The steps whose answers differ between two servers.
fn differing(a: &stub::Stub, b: &stub::Stub, steps: &[Step]) -> Vec<usize> {
    let left: Vec<_> = steps.iter().map(|s| send(&a.base, *s)).collect();
    let right: Vec<_> = steps.iter().map(|s| send(&b.base, *s)).collect();
    (0..steps.len()).filter(|i| left[*i] != right[*i]).collect()
}

// ---- OPT/DEPLOY-UNKNOWN-PARAM ------------------------------------------------------------------

const UNKNOWN: &str = "OPT/DEPLOY-UNKNOWN-PARAM";
const DEPLOY_FEATURES: &[&str] = &["verb-reference-deployment", "code-management", "source-languages"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Deploy {
    Compliant,
    /// No `errors` entry, which is only a SHOULD.
    NoErrorsEntry,
    Ignores,
    DeploysThenRefuses,
    DetailSilent,
    WrongStatus,
    WrongCode,
}

const KNOWN: &[&str] = &[
    "verb",
    "kind",
    "exec",
    "lang",
    "wall_ms",
    "fuel",
    "mem_mb",
    "object",
    "compose",
    "event",
    "llm",
    "webhook",
    "description",
    "http",
    "input_schema",
    "output_schema",
    "runs_as",
    "calls",
    "public",
    "produces",
];

fn deploy_server(mode: Deploy, features: &'static [&'static str], log: Log) -> stub::Stub {
    let verbs: Mutex<BTreeMap<String, String>> = Mutex::default();
    serve(move |req: &Req| {
        note(&log, req);
        let mut verbs = verbs.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let listed = verbs.iter().map(|(r, k)| entry(r, k)).collect();
            return Reply::json(200, features_doc(features, listed));
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let route = req.query("verb").unwrap_or_default();
            let kind = req.query("kind").unwrap_or_else(|| "action".into());
            let query = req.target.split_once('?').map_or("", |(_, q)| q);
            let unknown = query
                .split('&')
                .map(|kv| stub::percent_decode(kv.split('=').next().unwrap_or("")))
                .find(|k| !k.is_empty() && !KNOWN.contains(&k.as_str()));
            if let Some(name) = unknown.filter(|_| mode != Deploy::Ignores) {
                let detail = match mode {
                    Deploy::DetailSilent => "the query is not valid".to_string(),
                    _ => format!("unrecognized query parameter '{name}'"),
                };
                let status = if mode == Deploy::WrongStatus { 422 } else { 400 };
                let code = if mode == Deploy::WrongCode { "forbidden" } else { "invalid-input" };
                let mut body = json!({"title": "refused", "status": status, "restact_code": code, "detail": detail});
                if !matches!(mode, Deploy::NoErrorsEntry | Deploy::DetailSilent) {
                    body["errors"] = json!([{"source": {"parameter": name}}]);
                }
                if mode == Deploy::DeploysThenRefuses {
                    verbs.insert(route, kind);
                }
                return Reply { content_type: "application/problem+json", ..Reply::json(status, body) };
            }
            let replaced = verbs.insert(route, kind).is_some();
            return Reply::empty(if replaced { 200 } else { 201 });
        }
        let Some(path) = act_path(req) else { return not_found() };
        let (route, facet) = match path.rsplit_once('/') {
            Some((r, f @ ("code" | "meta" | "policy"))) if r.contains(':') => (r.to_string(), Some(f.to_string())),
            _ => (path.clone(), None),
        };
        let Some(found) = verbs.keys().find(|r| serves(r, &route)).cloned() else { return not_found() };
        match (req.method.as_str(), facet.as_deref()) {
            ("DELETE", Some("code")) => {
                verbs.remove(&found);
                Reply::empty(204)
            }
            ("OPTIONS", _) => Reply::empty(204).with_header("allow", "GET, HEAD, POST, OPTIONS"),
            _ => Reply::json(200, json!("ok")),
        }
    })
}

#[test]
fn deploy_stubs_differ_only_in_the_fault() {
    let steps: &[Step] = &[
        ("POST", "/act/modules?verb=a/b:v&kind=action", &[], "src"),
        ("POST", "/act/modules?verb=a/b:v&kind=action", &[], "src"),
        ("POST", "/act/a/b:v", &[], ""),
        ("POST", "/act/modules?verb=a/c:v&kind=action&nope=1", &[], "src"),
        ("POST", "/act/a/c:v", &[], ""),
        ("GET", "/.well-known/restact", &[], ""),
    ];
    for (mode, want) in [
        (Deploy::Compliant, vec![]),
        (Deploy::NoErrorsEntry, vec![3]),
        (Deploy::Ignores, vec![3, 4, 5]),
        (Deploy::DeploysThenRefuses, vec![4, 5]),
        (Deploy::DetailSilent, vec![3]),
        (Deploy::WrongStatus, vec![3]),
        (Deploy::WrongCode, vec![3]),
    ] {
        let good = deploy_server(Deploy::Compliant, DEPLOY_FEATURES, Log::default());
        let other = deploy_server(mode, DEPLOY_FEATURES, Log::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn an_unknown_deploy_parameter_refused_and_named_passes() {
    let log = Log::default();
    let srv = deploy_server(Deploy::Compliant, DEPLOY_FEATURES, log.clone());
    let rep = run(&srv, UNKNOWN);
    assert_eq!(rep.tag(UNKNOWN), "PASS", "{}", rep.dump());
    assert!(
        rep.stdout.lines().any(|l| l.contains(UNKNOWN) && l.contains("core §The reference upload")),
        "{}",
        rep.dump()
    );
    assert!(logged(&log, "POST", "/act/modules?"), "the check never deployed: {:?}", log.lock().unwrap());
}

#[test]
fn a_deploy_the_server_wrongly_accepts_is_removed() {
    for mode in [Deploy::Ignores, Deploy::DeploysThenRefuses] {
        let log = Log::default();
        let srv = deploy_server(mode, DEPLOY_FEATURES, log.clone());
        let rep = run(&srv, UNKNOWN);
        assert_eq!(rep.tag(UNKNOWN), "FAIL", "{mode:?}: {}", rep.dump());
        let lines = log.lock().unwrap();
        let removed = lines.iter().any(|l| l.starts_with("DELETE /act/confparam") && l.ends_with(":v/code"));
        assert!(removed, "{mode:?}: the verb stays: {lines:?}");
    }
}

#[test]
fn a_refusal_without_an_errors_entry_is_a_warning() {
    let srv = deploy_server(Deploy::NoErrorsEntry, DEPLOY_FEATURES, Log::default());
    let rep = run(&srv, UNKNOWN);
    assert_eq!(rep.tag(UNKNOWN), "WARN", "{}", rep.dump());
}

#[test]
fn a_server_that_mishandles_an_unknown_deploy_parameter_fails() {
    for (mode, words) in [
        (Deploy::Ignores, &["201"][..]),
        (Deploy::DeploysThenRefuses, &["deploy"]),
        (Deploy::DetailSilent, &["detail", "name"]),
        (Deploy::WrongStatus, &["422"]),
        (Deploy::WrongCode, &["invalid-input"]),
    ] {
        let srv = deploy_server(mode, DEPLOY_FEATURES, Log::default());
        assert_fail_naming(&run(&srv, UNKNOWN), UNKNOWN, words, &format!("{mode:?}"));
    }
}

#[test]
fn unknown_deploy_parameter_skips_without_the_reference_profile() {
    let srv = deploy_server(Deploy::Compliant, &["code-management"], Log::default());
    assert_skip_names(&run(&srv, UNKNOWN), UNKNOWN, "verb-reference-deployment");
}

// ---- CORE/VPROP-QUERY ---------------------------------------------------------------------------

const PROP_QUERY: &str = "CORE/VPROP-QUERY";

#[derive(Clone, Copy, PartialEq, Debug)]
enum PropQuery {
    Compliant,
    /// No `errors` entry, which is only a SHOULD.
    NoErrorsEntry,
    /// Every property but `meta` ignores the query.
    IgnoresAllButMeta,
    /// Compares the name as it was sent, so an encoded one passes.
    ComparesRawNames,
    IgnoresOnDelete,
    DeletesThenRefuses,
    IgnoresOnPolicyPut,
    WritesPolicyThenRefuses,
    DetailSilent,
    EchoesTheValue,
    WrongStatus,
    WrongCode,
    /// Only `meta` is exposed.
    OnlyMeta,
    /// No property serves `GET` or takes a write.
    NoReads,
}

fn property_query_server(mode: PropQuery, features: &'static [&'static str], log: Log) -> stub::Stub {
    let verbs: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::from(["conf:wc".to_string()]));
    let policy = Mutex::new("default".to_string());
    serve(move |req: &Req| {
        note(&log, req);
        let mut verbs = verbs.lock().unwrap();
        let mut policy = policy.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let listed = verbs.iter().map(|r| entry(r, "function")).collect();
            return Reply::json(200, features_doc(features, listed));
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let new = verbs.insert(req.query("verb").unwrap_or_default());
            return Reply::empty(if new { 201 } else { 200 });
        }
        let Some(path) = act_path(req) else { return not_found() };
        let Some((route, property)) = path.rsplit_once('/').filter(|(r, _)| r.contains(':')) else {
            return if verbs.contains(&path) { Reply::json(200, json!("1")) } else { not_found() };
        };
        let exposed = match mode {
            PropQuery::OnlyMeta => property == "meta",
            _ => ["code", "policy", "meta", "history"].contains(&property),
        };
        if !exposed || !verbs.contains(route) {
            return not_found();
        }
        if req.method == "OPTIONS" {
            let allow = match (mode, property) {
                (PropQuery::NoReads, _) => "OPTIONS",
                (_, "code") => "GET, HEAD, PUT, DELETE, OPTIONS",
                (_, "policy") => "GET, HEAD, PUT, OPTIONS",
                _ => "GET, HEAD, OPTIONS",
            };
            return Reply::empty(204).with_header("allow", allow);
        }
        let sent = req.target.split_once('?').map(|(_, q)| q.split_once('=').unwrap_or((q, "")));
        let ignored = match mode {
            PropQuery::IgnoresAllButMeta => property != "meta",
            PropQuery::ComparesRawNames => sent.is_some_and(|(n, _)| n.contains('%')),
            PropQuery::IgnoresOnDelete => req.method == "DELETE",
            PropQuery::IgnoresOnPolicyPut => req.method == "PUT",
            _ => false,
        };
        if let Some((name, value)) = sent.filter(|_| !ignored) {
            if mode == PropQuery::DeletesThenRefuses && req.method == "DELETE" {
                verbs.remove(route);
            }
            if mode == PropQuery::WritesPolicyThenRefuses && req.method == "PUT" {
                *policy = String::from_utf8_lossy(&req.body).into_owned();
            }
            let name = stub::percent_decode(name);
            let detail = match mode {
                PropQuery::DetailSilent => "the query is not valid".to_string(),
                PropQuery::EchoesTheValue => format!("'{name}' is refused (sent '{value}')"),
                _ => format!("'{name}' is refused"),
            };
            let status = if mode == PropQuery::WrongStatus { 422 } else { 400 };
            let code = if mode == PropQuery::WrongCode { "forbidden" } else { "invalid-input" };
            let mut body = json!({"title": "refused", "status": status, "restact_code": code, "detail": detail});
            if mode != PropQuery::NoErrorsEntry {
                body["errors"] = json!([{"source": {"parameter": name}}]);
            }
            return Reply { content_type: "application/problem+json", ..Reply::json(status, body) };
        }
        if req.method == "DELETE" {
            verbs.remove(route);
            return Reply::empty(204);
        }
        if req.method == "PUT" {
            *policy = String::from_utf8_lossy(&req.body).into_owned();
            return Reply::empty(204);
        }
        Reply::json(200, json!({"route": route, "policy": *policy}))
    })
}

#[test]
fn property_query_stubs_differ_only_in_the_fault() {
    let steps: &[Step] = &[
        ("GET", "/act/conf:wc/meta", &[], ""),
        ("GET", "/act/conf:wc/meta?zz=1", &[], ""),
        ("GET", "/act/conf:wc/code?zz=1", &[], ""),
        ("GET", "/act/conf:wc/code?%7Az=1", &[], ""),
        ("PUT", "/act/conf:wc/policy?zz=1", &[], "{}"),
        ("GET", "/act/conf:wc/policy", &[], ""),
        ("DELETE", "/act/conf:wc/code?zz=1", &[], ""),
        ("GET", "/act/conf:wc", &[], ""),
    ];
    for (mode, want) in [
        (PropQuery::Compliant, vec![]),
        (PropQuery::NoErrorsEntry, vec![1, 2, 3, 4, 6]),
        (PropQuery::IgnoresAllButMeta, vec![2, 3, 4, 5, 6, 7]),
        (PropQuery::ComparesRawNames, vec![3]),
        (PropQuery::IgnoresOnDelete, vec![6, 7]),
        (PropQuery::DeletesThenRefuses, vec![7]),
        (PropQuery::IgnoresOnPolicyPut, vec![4, 5]),
        (PropQuery::WritesPolicyThenRefuses, vec![5]),
        (PropQuery::DetailSilent, vec![1, 2, 3, 4, 6]),
        (PropQuery::EchoesTheValue, vec![1, 2, 3, 4, 6]),
        (PropQuery::WrongStatus, vec![1, 2, 3, 4, 6]),
        (PropQuery::WrongCode, vec![1, 2, 3, 4, 6]),
        (PropQuery::OnlyMeta, vec![2, 3, 4, 5, 6]),
        // `differing` compares statuses and bodies; an `Allow` alone does not show.
        (PropQuery::NoReads, vec![]),
    ] {
        let good = property_query_server(PropQuery::Compliant, DEPLOY_FEATURES, Log::default());
        let other = property_query_server(mode, DEPLOY_FEATURES, Log::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn a_property_that_refuses_and_names_an_unknown_parameter_passes() {
    let log = Log::default();
    let srv = property_query_server(PropQuery::Compliant, DEPLOY_FEATURES, log.clone());
    let rep = run(&srv, PROP_QUERY);
    assert_eq!(rep.tag(PROP_QUERY), "PASS", "{}", rep.dump());
    let section = "core §Verb properties (the program itself)";
    assert!(rep.stdout.lines().any(|l| l.contains(PROP_QUERY) && l.contains(section)), "{}", rep.dump());
    for property in ["code", "policy", "meta", "history"] {
        assert!(logged(&log, "GET", &format!("conf:wc/{property}?")), "{property} was not asked");
    }
    assert!(!logged(&log, "GET", "/props"), "the check read a property the server does not expose");
    assert!(logged(&log, "DELETE", ":v/code?"), "the DELETE was not asked: {:?}", log.lock().unwrap());
    assert!(logged(&log, "PUT", ":v/policy?"), "the PUT was not asked: {:?}", log.lock().unwrap());
    assert!(!logged(&log, "PUT", "conf:wc/"), "a shared verb's property was written");
    let lines = log.lock().unwrap();
    assert!(lines.iter().any(|l| l.starts_with("DELETE ") && l.ends_with(":v/code")), "the fixture stays: {lines:?}");
    assert!(!lines.iter().any(|l| l.starts_with("DELETE ") && l.contains("conf:wc")), "a shared verb: {lines:?}");
}

#[test]
fn a_property_that_mishandles_an_unknown_parameter_fails() {
    for (mode, words) in [
        (PropQuery::IgnoresAllButMeta, &["code"][..]),
        (PropQuery::ComparesRawNames, &["%5Fx", "%7Az"]),
        (PropQuery::IgnoresOnDelete, &["DELETE"]),
        (PropQuery::DeletesThenRefuses, &["DELETE"]),
        (PropQuery::IgnoresOnPolicyPut, &["policy?zz=: status 204"]),
        (PropQuery::WritesPolicyThenRefuses, &["changed the policy"]),
        (PropQuery::DetailSilent, &["detail"]),
        (PropQuery::EchoesTheValue, &["echoes"]),
        (PropQuery::WrongStatus, &["422"]),
        (PropQuery::WrongCode, &["invalid-input"]),
    ] {
        let srv = property_query_server(mode, DEPLOY_FEATURES, Log::default());
        assert_fail_naming(&run(&srv, PROP_QUERY), PROP_QUERY, words, &format!("{mode:?}"));
    }
}

#[test]
fn a_property_refusal_without_an_errors_entry_is_a_warning() {
    let srv = property_query_server(PropQuery::NoErrorsEntry, DEPLOY_FEATURES, Log::default());
    let rep = run(&srv, PROP_QUERY);
    assert_eq!(rep.tag(PROP_QUERY), "WARN", "{}", rep.dump());
}

#[test]
fn the_property_query_check_asks_only_what_the_server_offers() {
    let log = Log::default();
    let srv = property_query_server(PropQuery::OnlyMeta, DEPLOY_FEATURES, log.clone());
    let rep = run(&srv, PROP_QUERY);
    assert_eq!(rep.tag(PROP_QUERY), "PASS", "{}", rep.dump());
    assert!(!logged(&log, "GET", "/code") && !logged(&log, "DELETE", "/code?"), "{:?}", log.lock().unwrap());

    let log = Log::default();
    let srv = property_query_server(PropQuery::Compliant, &[], log.clone());
    let rep = run(&srv, PROP_QUERY);
    assert_eq!(rep.tag(PROP_QUERY), "PASS", "{}", rep.dump());
    assert!(!logged(&log, "POST", "/act/modules"), "no reference upload is advertised: {:?}", log.lock().unwrap());

    let srv = property_query_server(PropQuery::NoReads, DEPLOY_FEATURES, Log::default());
    assert_skip_names(&run(&srv, PROP_QUERY), PROP_QUERY, "GET");
}

// ---- OPT/DEPLOY-KIND-REQUIRED ------------------------------------------------------------------

const KIND: &str = "OPT/DEPLOY-KIND-REQUIRED";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kindless {
    Compliant,
    DefaultsToAction,
    /// Refuses it for a new verb, then takes it over a deployed one.
    ReplacementDefaults,
    DeploysThenRefuses,
    DetailSilent,
    WrongStatus,
    WrongCode,
}

fn kind_server(mode: Kindless, features: &'static [&'static str], log: Log) -> stub::Stub {
    let verbs: Mutex<BTreeMap<String, String>> = Mutex::default();
    serve(move |req: &Req| {
        note(&log, req);
        let mut verbs = verbs.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let listed = verbs.iter().map(|(r, k)| entry(r, k)).collect();
            return Reply::json(200, features_doc(features, listed));
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let route = req.query("verb").unwrap_or_default();
            let taken = match req.query("kind") {
                Some(k) => Some(k),
                None if mode == Kindless::DefaultsToAction => Some("action".into()),
                None if mode == Kindless::ReplacementDefaults && verbs.contains_key(&route) => Some("action".into()),
                None => None,
            };
            let Some(kind) = taken else {
                if mode == Kindless::DeploysThenRefuses {
                    verbs.insert(route, "action".into());
                }
                let status = if mode == Kindless::WrongStatus { 422 } else { 400 };
                let code = if mode == Kindless::WrongCode { "forbidden" } else { "invalid-input" };
                let detail = if mode == Kindless::DetailSilent {
                    "the query is not valid"
                } else {
                    "kind is required: 'function' or 'action'"
                };
                return problem(status, code, detail);
            };
            let replaced = verbs.insert(route, kind).is_some();
            return Reply::empty(if replaced { 200 } else { 201 });
        }
        let Some(path) = act_path(req) else { return not_found() };
        let (route, facet) = match path.rsplit_once('/') {
            Some((r, "code")) if r.contains(':') => (r.to_string(), true),
            _ => (path.clone(), false),
        };
        let Some(kind) = verbs.get(&route).cloned() else { return not_found() };
        match (req.method.as_str(), facet) {
            ("DELETE", true) => {
                verbs.remove(&route);
                Reply::empty(204)
            }
            ("GET", false) if kind == "function" => Reply::json(200, json!(2)),
            _ => problem(405, "method-not-allowed", "wrong method for this kind"),
        }
    })
}

#[test]
fn kind_stubs_differ_only_in_the_fault() {
    let steps: &[Step] = &[
        ("POST", "/act/modules?verb=a:new", &[], "src"),
        ("GET", "/act/a:new", &[], ""),
        ("POST", "/act/modules?verb=a:old&kind=function", &[], "src"),
        ("POST", "/act/modules?verb=a:old", &[], "src"),
        ("GET", "/act/a:old", &[], ""),
    ];
    for (mode, want) in [
        (Kindless::Compliant, vec![]),
        (Kindless::DefaultsToAction, vec![0, 1, 3, 4]),
        (Kindless::ReplacementDefaults, vec![3, 4]),
        (Kindless::DeploysThenRefuses, vec![1, 4]),
        (Kindless::DetailSilent, vec![0, 3]),
        (Kindless::WrongStatus, vec![0, 3]),
        (Kindless::WrongCode, vec![0, 3]),
    ] {
        let good = kind_server(Kindless::Compliant, DEPLOY_FEATURES, Log::default());
        let other = kind_server(mode, DEPLOY_FEATURES, Log::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn an_upload_without_kind_refused_twice_passes() {
    let log = Log::default();
    let srv = kind_server(Kindless::Compliant, DEPLOY_FEATURES, log.clone());
    let rep = run(&srv, KIND);
    assert_eq!(rep.tag(KIND), "PASS", "{}", rep.dump());
    assert!(logged(&log, "POST", ":old&kind=function"), "no replacement leg: {:?}", log.lock().unwrap());
    let kindless =
        log.lock().unwrap().iter().filter(|l| l.starts_with("POST /act/modules?") && !l.contains("kind=")).count();
    assert_eq!(kindless, 2, "{:?}", log.lock().unwrap());
}

#[test]
fn a_server_that_mishandles_a_missing_kind_fails_and_is_cleaned_up() {
    for (mode, words) in [
        (Kindless::DefaultsToAction, &["new verb"][..]),
        (Kindless::ReplacementDefaults, &["replacement"]),
        (Kindless::DeploysThenRefuses, &["deployed"]),
        (Kindless::DetailSilent, &["detail"]),
        (Kindless::WrongStatus, &["422"]),
        (Kindless::WrongCode, &["invalid-input"]),
    ] {
        let log = Log::default();
        let srv = kind_server(mode, DEPLOY_FEATURES, log.clone());
        assert_fail_naming(&run(&srv, KIND), KIND, words, &format!("{mode:?}"));
        let lines = log.lock().unwrap();
        for leg in [":new/code", ":old/code"] {
            let removed = lines.iter().any(|l| l.starts_with("DELETE /act/confkind") && l.ends_with(leg));
            assert!(removed, "{mode:?}: no cleanup of {leg}: {lines:?}");
        }
    }
}

#[test]
fn the_missing_kind_check_skips_without_the_reference_profile() {
    let srv = kind_server(Kindless::Compliant, &["code-management"], Log::default());
    assert_skip_names(&run(&srv, KIND), KIND, "verb-reference-deployment");
}

// ---- OPT/DEPLOY-LANGUAGE -----------------------------------------------------------------------

const LANGUAGE: &str = "OPT/DEPLOY-LANGUAGE";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Untyped {
    Compliant,
    /// Reads `lang` alone and takes its absence as a component.
    IgnoresContentType,
    DefaultsToWasm,
    DeploysThenRefuses,
    WrongStatus,
    WrongCode,
}

fn language_server(mode: Untyped, languages: &'static [&'static str], log: Log) -> stub::Stub {
    let verbs: Mutex<BTreeMap<String, String>> = Mutex::default();
    serve(move |req: &Req| {
        note(&log, req);
        let mut verbs = verbs.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let mut doc = features_doc(DEPLOY_FEATURES, verbs.keys().map(|r| entry(r, "function")).collect());
            doc["service"]["acceptedSourceLanguages"] = json!(languages);
            return Reply::json(200, doc);
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let route = req.query("verb").unwrap_or_default();
            let typed = req.header("content-type").map(String::from).filter(|_| mode != Untyped::IgnoresContentType);
            let wasm = || {
                matches!(mode, Untyped::IgnoresContentType | Untyped::DefaultsToWasm).then(|| "application/wasm".into())
            };
            let Some(lang) = req.query("lang").or(typed).or_else(wasm) else {
                if mode == Untyped::DeploysThenRefuses {
                    verbs.insert(route, "application/wasm".into());
                }
                let status = if mode == Untyped::WrongStatus { 400 } else { 415 };
                let code = if mode == Untyped::WrongCode { "invalid-input" } else { "unsupported-language" };
                return problem(status, code, "the upload names no source language");
            };
            if !languages.contains(&lang.as_str()) {
                return problem(415, "unsupported-language", "no runtime for this language");
            }
            if lang == "application/wasm" && req.body.starts_with(b"function") {
                return problem(400, "invalid-component", "not a component");
            }
            verbs.insert(route, lang);
            return Reply::empty(201);
        }
        let Some(path) = act_path(req) else { return not_found() };
        if let ("DELETE", Some(route)) = (req.method.as_str(), path.strip_suffix("/code")) {
            return if verbs.remove(route).is_some() { Reply::empty(204) } else { not_found() };
        }
        match verbs.get(&path).map(String::as_str) {
            Some("text/javascript") => Reply::json(200, json!("typed")),
            Some(_) => Reply::json(200, json!(2)),
            None => not_found(),
        }
    })
}

const WASM_AND_JS: &[&str] = &["application/wasm", "text/javascript"];

#[test]
fn language_stubs_differ_only_in_the_fault() {
    let (wasm, js) = (&[("content-type", "application/wasm")][..], &[("content-type", "text/javascript")][..]);
    let steps: &[Step] = &[
        ("POST", "/act/modules?verb=a:wasm&kind=function", wasm, "bytes"),
        ("GET", "/act/a:wasm", &[], ""),
        ("POST", "/act/modules?verb=a:js&kind=function", js, "function invoke(i){}"),
        ("GET", "/act/a:js", &[], ""),
        ("POST", "/act/modules?verb=a:none&kind=function", &[], "bytes"),
        ("GET", "/act/a:none", &[], ""),
    ];
    for (mode, want) in [
        (Untyped::Compliant, vec![]),
        (Untyped::IgnoresContentType, vec![2, 3, 4, 5]),
        (Untyped::DefaultsToWasm, vec![4, 5]),
        (Untyped::DeploysThenRefuses, vec![5]),
        (Untyped::WrongStatus, vec![4]),
        (Untyped::WrongCode, vec![4]),
    ] {
        let good = language_server(Untyped::Compliant, WASM_AND_JS, Log::default());
        let other = language_server(mode, WASM_AND_JS, Log::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn an_upload_whose_content_type_names_the_language_passes() {
    for (languages, script) in [(WASM_AND_JS, true), (&WASM_AND_JS[..1], false)] {
        let log = Log::default();
        let srv = language_server(Untyped::Compliant, languages, log.clone());
        let rep = run(&srv, LANGUAGE);
        assert_eq!(rep.tag(LANGUAGE), "PASS", "{}", rep.dump());
        assert_eq!(logged(&log, "POST", ":js&kind="), script, "{languages:?}: {:?}", log.lock().unwrap());
        assert!(!logged(&log, "POST", "lang="), "the check sends no lang: {:?}", log.lock().unwrap());
    }
}

#[test]
fn a_server_that_mishandles_a_missing_lang_fails_and_is_cleaned_up() {
    for (mode, words) in [
        (Untyped::IgnoresContentType, &["text/javascript without lang"][..]),
        (Untyped::DefaultsToWasm, &["neither lang nor"]),
        (Untyped::DeploysThenRefuses, &["still deployed"]),
        (Untyped::WrongStatus, &["400"]),
        (Untyped::WrongCode, &["invalid-input"]),
    ] {
        let log = Log::default();
        let srv = language_server(mode, WASM_AND_JS, log.clone());
        assert_fail_naming(&run(&srv, LANGUAGE), LANGUAGE, words, &format!("{mode:?}"));
        let lines = log.lock().unwrap();
        for leg in [":wasm/code", ":js/code", ":none/code"] {
            let removed = lines.iter().any(|l| l.starts_with("DELETE /act/conflang") && l.ends_with(leg));
            assert!(removed, "{mode:?}: no cleanup of {leg}: {lines:?}");
        }
    }
}

// ---- OPT/PROPDEF-01: the non-inherit member ----------------------------------------------------

const PROPDEF: &str = "OPT/PROPDEF-01";
const PROPDEF_FEATURES: &[&str] = &["property-inheritance", "data-plane", "data-properties"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Defaults {
    Compliant,
    AppliesNonInherit,
    NullsNonInherit,
}

fn propdef_server(mode: Defaults, put_status: u16, features: &'static [&'static str], log: Log) -> stub::Stub {
    type State = (BTreeMap<String, Vec<Value>>, BTreeMap<String, Map<String, Value>>);
    let state: Mutex<State> = Mutex::default();
    serve(move |req: &Req| {
        note(&log, req);
        let (decls, objects) = &mut *state.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            return Reply::json(200, features_doc(features, vec![]));
        }
        let Some(path) = act_path(req) else { return not_found() };
        if let Some(route) = path.strip_suffix("/props") {
            if req.method == "OPTIONS" {
                return props_options();
            }
            let v: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let carrier = route.split(':').next().unwrap_or("").to_string();
            decls.insert(carrier, v["dataProperties"].as_array().cloned().unwrap_or_default());
            return Reply::empty(204);
        }
        match req.method.as_str() {
            "PUT" => {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                objects.insert(path, v.as_object().cloned().unwrap_or_default());
                Reply::empty(put_status)
            }
            "GET" => {
                let Some(mut data) = objects.get(&path).cloned() else { return not_found() };
                for d in decls.iter().filter(|(c, _)| path.starts_with(c.as_str())).flat_map(|(_, d)| d) {
                    let name = d["name"].as_str().unwrap_or("").to_string();
                    if data.contains_key(&name) || d.get("default").is_none() {
                        continue;
                    }
                    if d["inherit"] == true || mode == Defaults::AppliesNonInherit {
                        data.insert(name, d["default"].clone());
                    } else if mode == Defaults::NullsNonInherit {
                        data.insert(name, Value::Null);
                    }
                }
                Reply::json(200, Value::Object(data))
            }
            _ => Reply::empty(204),
        }
    })
}

#[test]
fn propdef_stubs_differ_only_in_the_fault() {
    let decls = r#"{"dataProperties":[{"name":"hue","default":"amber","inherit":true},{"name":"own","default":"x"}]}"#;
    let steps: &[Step] = &[
        ("PUT", "/act/dp-default:carry/props", &[], decls),
        ("PUT", "/act/dp-default/1", &[], r#"{"x":"1"}"#),
        ("GET", "/act/dp-default/1", &[], ""),
    ];
    for mode in [Defaults::AppliesNonInherit, Defaults::NullsNonInherit] {
        let good = propdef_server(Defaults::Compliant, 201, PROPDEF_FEATURES, Log::default());
        let bad = propdef_server(mode, 201, PROPDEF_FEATURES, Log::default());
        assert_eq!(differing(&good, &bad, steps), [2], "{mode:?}");
    }
}

#[test]
fn an_absent_non_inherit_property_passes_under_every_store_status() {
    for status in [200, 201, 204] {
        let log = Log::default();
        let srv = propdef_server(Defaults::Compliant, status, PROPDEF_FEATURES, log.clone());
        let rep = run(&srv, PROPDEF);
        assert_eq!(rep.tag(PROPDEF), "PASS", "{status}: {}", rep.dump());
        assert!(logged(&log, "GET", "/act/dp-default/"), "{:?}", log.lock().unwrap());
    }
}

#[test]
fn a_default_read_on_a_non_inherit_property_fails() {
    for mode in [Defaults::AppliesNonInherit, Defaults::NullsNonInherit] {
        let srv = propdef_server(mode, 201, PROPDEF_FEATURES, Log::default());
        assert_fail_naming(&run(&srv, PROPDEF), PROPDEF, &["non-inherit"], &format!("{mode:?}"));
    }
}

#[test]
fn propdef_skips_without_property_inheritance() {
    let srv = propdef_server(Defaults::Compliant, 201, &["data-plane"], Log::default());
    assert_skip_names(&run(&srv, PROPDEF), PROPDEF, "property-inheritance");
}

// ---- OPT/CAS-INHERITED and OPT/CAS-DEFAULT: set-at-if on a property the object does not store ---

const CAS_IDS: [&str; 2] = ["OPT/CAS-INHERITED", "OPT/CAS-DEFAULT"];
const CAS_FEATURES: &[&str] =
    &["object-cas", "property-inheritance", "data-plane", "data-properties", "object-data-access", "source-languages"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Cas {
    Compliant,
    /// Compares with what the object stores: none matches, the current value does not.
    ComparesStored,
    /// Refuses none where there is a current value, but compares a given `expected` with what the object stores.
    ComparesGivenWithStored,
    /// Refuses none where there is a current value, and takes any given `expected`.
    TakesAnyGiven,
    /// Writes whatever `expected` is, and answers that it swapped.
    Unconditional,
    /// Refuses, but writes all the same.
    WritesOnRefusal,
    /// Answers that it swapped and stores nothing.
    StoresNothing,
    /// Stores the value on the object above.
    WritesAbove,
}

fn cas_server(mode: Cas, features: &'static [&'static str]) -> stub::Stub {
    type State = (BTreeMap<String, Vec<Value>>, BTreeMap<String, Map<String, Value>>);
    let state: Mutex<State> = Mutex::default();
    serve(move |req: &Req| {
        let (decls, objects) = &mut *state.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let mut doc = features_doc(features, vec![]);
            doc["service"]["acceptedSourceLanguages"] = json!(["text/javascript"]);
            return Reply::json(200, doc);
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            return Reply::json(201, json!({}));
        }
        let Some(path) = act_path(req) else { return not_found() };
        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
        if let Some(route) = path.strip_suffix("/props") {
            if req.method == "OPTIONS" {
                return props_options();
            }
            let carrier = route.split(':').next().unwrap_or("").to_string();
            decls.insert(carrier, body["dataProperties"].as_array().cloned().unwrap_or_default());
            return Reply::empty(204);
        }
        let current = |objects: &BTreeMap<String, Map<String, Value>>, at: &str| {
            let above = at.rsplit_once('/').map_or("", |(above, _)| above);
            let default = || decls.get(above)?.iter().find(|d| d["name"] == "hue")?.get("default").cloned();
            let held = |p: &str| objects.get(p)?.get("hue").cloned();
            held(at).or_else(|| held(above)).or_else(default).unwrap_or(Value::Null)
        };
        match (req.method.as_str(), path.ends_with(":swap")) {
            ("POST", true) => {
                let at = body["path"].as_str().unwrap_or("").to_string();
                let now = current(objects, &at);
                let say = |body: String| Reply { content_type: "text/plain", body, ..Reply::empty(200) };
                if body["op"] == "get" {
                    return say(now.as_str().map_or("none".into(), |v| format!("got:{v}")));
                }
                let compared = match mode {
                    Cas::ComparesGivenWithStored if body["exp"].is_null() => now,
                    Cas::ComparesStored | Cas::ComparesGivenWithStored => {
                        objects[&at].get("hue").cloned().unwrap_or(Value::Null)
                    }
                    _ => now,
                };
                let matched = body["exp"] == compared
                    || mode == Cas::Unconditional
                    || (mode == Cas::TakesAnyGiven && !body["exp"].is_null());
                let target = match mode {
                    Cas::WritesAbove => at.rsplit_once('/').unwrap().0.to_string(),
                    _ => at,
                };
                if (matched && mode != Cas::StoresNothing) || mode == Cas::WritesOnRefusal {
                    objects.entry(target).or_default().insert("hue".into(), body["v"].clone());
                }
                say(if matched { "swapped" } else { "precondition-failed" }.into())
            }
            ("PUT", _) => {
                objects.insert(path, body.as_object().cloned().unwrap_or_default());
                Reply::empty(201)
            }
            ("GET", _) => {
                let Some(mut data) = objects.get(&path).cloned() else { return not_found() };
                data.insert("hue".into(), current(objects, &path));
                Reply::json(200, Value::Object(data))
            }
            _ => Reply::empty(204),
        }
    })
}

#[test]
fn a_swap_on_the_current_value_passes() {
    for id in CAS_IDS {
        let rep = run(&cas_server(Cas::Compliant, CAS_FEATURES), id);
        assert_eq!(rep.tag(id), "PASS", "{}", rep.dump());
    }
}

#[test]
fn a_swap_that_does_not_follow_the_current_value_fails() {
    for id in CAS_IDS {
        for (mode, word) in [
            (Cas::ComparesStored, "expected none"),
            (Cas::ComparesGivenWithStored, "expected = the current value"),
            (Cas::TakesAnyGiven, "a wrong expected"),
            (Cas::Unconditional, "expected none"),
            (Cas::WritesOnRefusal, "must write nothing"),
            (Cas::StoresNothing, "must store the value"),
            (Cas::WritesAbove, "must leave the object above"),
        ] {
            assert_fail_naming(&run(&cas_server(mode, CAS_FEATURES), id), id, &[word], &format!("{id} {mode:?}"));
        }
    }
}

#[test]
fn the_swap_checks_need_both_features() {
    for id in CAS_IDS {
        for missing in ["object-cas", "property-inheritance"] {
            let left: Vec<&'static str> = CAS_FEATURES.iter().copied().filter(|f| *f != missing).collect();
            assert_skip_names(&run(&cas_server(Cas::Compliant, left.leak()), id), id, missing);
        }
    }
}

// ---- OPT/WILDCARD-PROP-01 and CORE/WILDCARD-NAME-01 --------------------------------------------

const WILD_WRITE: &str = "OPT/WILDCARD-PROP-01";
const WILD_NAME: &str = "CORE/WILDCARD-NAME-01";
const WILD_FEATURES: &[&str] = &["code-management", "verb-reference-deployment"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Wildcard {
    Compliant,
    /// A policy write at `%7Bid%7D` also makes a definition for the literal object.
    LiteralPolicy,
    /// A code delete at `%7Bid%7D` removes nothing the wildcard serves.
    LiteralDelete,
    /// An invocation on an object named `{id}` does not resolve through the wildcard.
    LiteralObject,
    /// A verb's policy takes no `PUT`.
    NoPolicyPut,
    /// A verb's policy is not exposed at all.
    NoPolicy,
    /// A verb's code takes no `DELETE`.
    NoCodeDelete,
}

fn wildcard_server(mode: Wildcard, policy_status: u16, features: &'static [&'static str], log: Log) -> stub::Stub {
    // (definition route, kind); `conf/{id}:item` is the fixture setup deploys.
    let verbs: Mutex<Vec<(String, String)>> = Mutex::new(vec![("conf/{id}:item".into(), "function".into())]);
    serve(move |req: &Req| {
        note(&log, req);
        let mut verbs = verbs.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let listed = verbs.iter().map(|(r, k)| entry(r, k)).collect();
            return Reply::json(200, features_doc(features, listed));
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let route = req.query("verb").unwrap_or_default();
            let replaced = verbs.iter().any(|(r, _)| *r == route);
            if !replaced {
                verbs.push((route, req.query("kind").unwrap_or_else(|| "action".into())));
            }
            return Reply::empty(if replaced { 200 } else { 201 });
        }
        let Some(path) = act_path(req) else { return not_found() };
        match (req.method.as_str(), path.rsplit_once('/')) {
            ("OPTIONS", Some((_, "policy"))) => match mode {
                Wildcard::NoPolicy => not_found(),
                Wildcard::NoPolicyPut => Reply::empty(204).with_header("allow", "GET, HEAD, OPTIONS"),
                _ => Reply::empty(204).with_header("allow", "GET, HEAD, PUT, OPTIONS"),
            },
            ("OPTIONS", Some((_, "code"))) => match mode {
                Wildcard::NoCodeDelete => Reply::empty(204).with_header("allow", "GET, HEAD, PUT, OPTIONS"),
                _ => Reply::empty(204).with_header("allow", "GET, HEAD, PUT, DELETE, OPTIONS"),
            },
            ("PUT", Some((route, "policy"))) => {
                if mode == Wildcard::LiteralPolicy {
                    verbs.push((route.replace("{id}", "%7Bid%7D"), "action".into()));
                }
                Reply::empty(policy_status)
            }
            ("GET", Some((route, "policy"))) => match verbs.iter().any(|(r, _)| r == route) {
                true => Reply::json(200, json!({"execute": "public"})),
                false => not_found(),
            },
            ("DELETE", Some((route, "code"))) => {
                if mode != Wildcard::LiteralDelete {
                    verbs.retain(|(r, _)| r != route);
                }
                Reply::empty(204)
            }
            _ => {
                let literal = mode == Wildcard::LiteralObject && path.contains("{id}");
                if literal || !verbs.iter().any(|(r, _)| serves(r, &path)) {
                    return not_found();
                }
                let words = req.query("input").unwrap_or_default().split_whitespace().count();
                Reply::json(200, json!(words))
            }
        }
    })
}

#[test]
fn wildcard_stubs_differ_only_in_the_fault() {
    let steps: &[Step] = &[
        ("POST", "/act/modules?verb=w/%7Bid%7D:v&kind=action", &[], "src"),
        ("PUT", "/act/w/%7Bid%7D:v/policy", &[], r#"{"execute":"public"}"#),
        ("GET", "/.well-known/restact", &[], ""),
        ("DELETE", "/act/w/%7Bid%7D:v/code", &[], ""),
        ("POST", "/act/w/1:v", &[], ""),
        ("GET", "/act/conf/%7Bid%7D:item?input=a%20b", &[], ""),
        ("OPTIONS", "/act/conf:wc/policy", &[], ""),
        ("OPTIONS", "/act/conf:wc/code", &[], ""),
    ];
    for (mode, want) in [
        (Wildcard::Compliant, vec![]),
        (Wildcard::LiteralPolicy, vec![2]),
        (Wildcard::LiteralDelete, vec![4]),
        (Wildcard::LiteralObject, vec![5]),
        (Wildcard::NoPolicy, vec![6]),
        // `differing` compares statuses and bodies; an `Allow` alone does not show.
        (Wildcard::NoPolicyPut, vec![]),
        (Wildcard::NoCodeDelete, vec![]),
    ] {
        let good = wildcard_server(Wildcard::Compliant, 204, WILD_FEATURES, Log::default());
        let other = wildcard_server(mode, 204, WILD_FEATURES, Log::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn a_property_write_at_the_encoded_wildcard_passes_under_either_policy_status() {
    for status in [200, 204] {
        let log = Log::default();
        let srv = wildcard_server(Wildcard::Compliant, status, WILD_FEATURES, log.clone());
        let rep = run(&srv, WILD_WRITE);
        assert_eq!(rep.tag(WILD_WRITE), "PASS", "{status}: {}", rep.dump());
        assert!(logged(&log, "PUT", "%7Bid%7D") && logged(&log, "DELETE", "%7Bid%7D"), "{:?}", log.lock().unwrap());
    }
}

#[test]
fn a_property_write_that_takes_the_wildcard_as_a_literal_fails() {
    for mode in [Wildcard::LiteralPolicy, Wildcard::LiteralDelete] {
        let srv = wildcard_server(mode, 204, WILD_FEATURES, Log::default());
        let words = &["{id}", "%7Bid%7D", "wildcard", "sibling"];
        assert_fail_naming(&run(&srv, WILD_WRITE), WILD_WRITE, words, &format!("{mode:?}"));
    }
}

#[test]
fn a_wildcard_write_the_server_does_not_offer_is_skipped() {
    for (mode, word) in
        [(Wildcard::NoPolicy, "policy"), (Wildcard::NoPolicyPut, "PUT"), (Wildcard::NoCodeDelete, "DELETE")]
    {
        let log = Log::default();
        let srv = wildcard_server(mode, 204, WILD_FEATURES, log.clone());
        assert_skip_names(&run(&srv, WILD_WRITE), WILD_WRITE, word);
        assert!(!logged(&log, "PUT", "%7Bid%7D"), "{mode:?}: {:?}", log.lock().unwrap());
    }
}

#[test]
fn a_failed_wildcard_write_still_removes_its_fixtures() {
    let log = Log::default();
    let srv = wildcard_server(Wildcard::LiteralPolicy, 204, WILD_FEATURES, log.clone());
    let rep = run(&srv, WILD_WRITE);
    assert_eq!(rep.tag(WILD_WRITE), "FAIL", "{}", rep.dump());
    assert!(logged(&log, "DELETE", "%7Bid%7D:v/code"), "the verb stays: {:?}", log.lock().unwrap());
    assert!(removed_object(&log, "/act/confwild"), "the object stays: {:?}", log.lock().unwrap());
}

#[test]
fn an_object_named_like_the_wildcard_resolves_through_it() {
    let log = Log::default();
    let srv = wildcard_server(Wildcard::Compliant, 204, WILD_FEATURES, log.clone());
    let rep = run(&srv, WILD_NAME);
    assert_eq!(rep.tag(WILD_NAME), "PASS", "{}", rep.dump());
    assert!(logged(&log, "GET", "/act/conf/%7Bid%7D:item"), "{:?}", log.lock().unwrap());

    let srv = wildcard_server(Wildcard::LiteralObject, 204, WILD_FEATURES, Log::default());
    assert_fail_naming(&run(&srv, WILD_NAME), WILD_NAME, &["404"], "LiteralObject");
}

#[test]
fn the_wildcard_write_skips_without_code_management_and_the_name_check_still_runs() {
    let srv = wildcard_server(Wildcard::Compliant, 204, &[], Log::default());
    assert_skip_names(&run(&srv, WILD_WRITE), WILD_WRITE, "code-management");
    let rep = run(&srv, WILD_NAME);
    assert_eq!(rep.tag(WILD_NAME), "PASS", "{}", rep.dump());
}

#[test]
fn both_wildcard_checks_belong_to_the_core_profile() {
    let srv = wildcard_server(Wildcard::Compliant, 204, WILD_FEATURES, Log::default());
    for id in [WILD_WRITE, WILD_NAME] {
        let rep = run_with(&srv, id, true, &["--profile", "core"]);
        assert!(rep.stdout.lines().any(|l| l.contains(id) && l.contains("core §Grammar")), "{}", rep.dump());
    }
}

// ---- OPT/HOOK-CHAIN-BOUND ----------------------------------------------------------------------

const CHAIN: &str = "OPT/HOOK-CHAIN-BOUND";
const HOOK_FEATURES: &[&str] =
    &["lifecycle-hooks", "source-languages", "object-data-access", "data-plane", "verb-reference-deployment"];

/// How many times one data-plane write fires the hook.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Chain {
    /// The chain ends at this depth; 1 is a server that fires hooks on the data plane only.
    Bounded(u64),
    /// The same, one firing per later read.
    Later(u64),
    Never,
    /// Fires far past any sensible depth.
    Unbounded,
    /// Still firing, but only once per read: too few firings to tell from a deep bound.
    Slow,
    /// A second firing six seconds after the first, then no more.
    Paused,
    /// The server stops answering reads once a hook has fired.
    Wedged,
    /// The same, but the reads are refused `429`.
    Throttled,
}

#[derive(Default)]
struct Hooks {
    /// Hook route to the property its source writes.
    deployed: BTreeMap<String, String>,
    ever_deployed: usize,
    objects: BTreeMap<String, Map<String, Value>>,
    /// Object path to the property, firing count and first firing time of its hook.
    fired: BTreeMap<String, (String, u64, std::time::Instant)>,
}

fn hook_server(mode: Chain, features: &'static [&'static str], state: Arc<Mutex<Hooks>>) -> stub::Stub {
    serve(move |req: &Req| {
        let mut st = state.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let listed = st.deployed.keys().map(|r| entry(r, "action")).collect();
            return Reply::json(200, features_doc(features, listed));
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let route = req.query("verb").unwrap_or_default();
            let prop = written_prop(&req.body).unwrap_or_else(|| "n".into());
            st.ever_deployed += 1;
            let replaced = st.deployed.insert(route, prop).is_some();
            return Reply::empty(if replaced { 200 } else { 201 });
        }
        let Some(path) = act_path(req) else { return not_found() };
        if let Some(route) = path.strip_suffix("/code").filter(|_| req.method == "DELETE") {
            return match st.deployed.remove(route) {
                Some(_) => Reply::empty(204),
                None => not_found(),
            };
        }
        match req.method.as_str() {
            "PUT" if !path.contains(':') => {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let new = st.objects.insert(path.clone(), v.as_object().cloned().unwrap_or_default()).is_none();
                let name = format!("{path}:{}", if new { "onCreate" } else { "onChange" });
                let prop = st.deployed.iter().find(|(r, _)| serves(r, &name)).map(|(_, p)| p.clone());
                if let Some(prop) = prop.filter(|_| mode != Chain::Never) {
                    let count = match mode {
                        Chain::Bounded(n) => n,
                        _ => 1,
                    };
                    st.fired.insert(path, (prop, count, std::time::Instant::now()));
                }
                Reply::empty(if new { 201 } else { 204 })
            }
            "GET" if !path.contains(':') => {
                if mode == Chain::Wedged && !st.fired.is_empty() {
                    return problem(503, "unavailable", "busy");
                }
                if mode == Chain::Throttled && !st.fired.is_empty() {
                    return problem(429, "quota", "too many requests");
                }
                let Some(mut data) = st.objects.get(&path).cloned() else { return not_found() };
                if let Some((prop, count, first)) = st.fired.get_mut(&path) {
                    if mode == Chain::Paused && first.elapsed() >= std::time::Duration::from_secs(6) {
                        *count = 2;
                    }
                    data.insert(prop.clone(), Value::String(count.to_string()));
                    match mode {
                        Chain::Unbounded => *count += 100,
                        Chain::Slow => *count += 1,
                        Chain::Later(n) if *count < n => *count += 1,
                        _ => {}
                    }
                }
                Reply::json(200, Value::Object(data))
            }
            "DELETE" => {
                st.fired.remove(&path);
                match st.objects.remove(&path) {
                    Some(_) => Reply::empty(204),
                    None => not_found(),
                }
            }
            "PUT" => Reply::empty(204),
            "OPTIONS" => props_options(),
            _ => not_found(),
        }
    })
}

#[test]
fn hook_stubs_differ_only_in_the_fault() {
    let src = r#"function invoke(i){ obj.set("n", "1"); }"#;
    let steps: &[Step] = &[
        ("POST", "/act/modules?verb=h/%7Bid%7D:onChange&kind=action", &[], src),
        ("PUT", "/act/h/1", &[], "{}"),
        ("PUT", "/act/h/1", &[], r#"{"a":"1"}"#),
        ("GET", "/act/h/1", &[], ""),
        ("GET", "/act/h/1", &[], ""),
    ];
    for (mode, want) in [
        (Chain::Bounded(1), vec![]),
        (Chain::Never, vec![3, 4]),
        (Chain::Unbounded, vec![4]),
        (Chain::Slow, vec![4]),
        (Chain::Wedged, vec![3, 4]),
        (Chain::Throttled, vec![3, 4]),
    ] {
        let good = hook_server(Chain::Bounded(1), HOOK_FEATURES, Arc::default());
        let other = hook_server(mode, HOOK_FEATURES, Arc::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[track_caller]
fn assert_cleaned(state: &Arc<Mutex<Hooks>>, rep: &stub::Report) {
    let st = state.lock().unwrap();
    assert!(st.ever_deployed > 0, "the check deployed no hook: {}", rep.dump());
    assert!(st.deployed.is_empty(), "hooks left deployed: {:?}\n{}", st.deployed, rep.dump());
}

#[test]
fn a_hook_chain_that_ends_passes() {
    // Each run waits out the quiet period, so they run side by side.
    std::thread::scope(|scope| {
        for mode in [Chain::Bounded(1), Chain::Bounded(8), Chain::Later(5)] {
            scope.spawn(move || {
                let state: Arc<Mutex<Hooks>> = Arc::default();
                let srv = hook_server(mode, HOOK_FEATURES, state.clone());
                let rep = run(&srv, CHAIN);
                assert_eq!(rep.tag(CHAIN), "PASS", "{mode:?}: {}", rep.dump());
                assert!(rep.stdout.lines().any(|l| l.contains(CHAIN) && l.contains("events §")), "{}", rep.dump());
                assert_cleaned(&state, &rep);
            });
        }
    });
}

#[test]
fn a_chain_that_pauses_is_followed_to_its_end() {
    let state: Arc<Mutex<Hooks>> = Arc::default();
    let srv = hook_server(Chain::Paused, HOOK_FEATURES, state.clone());
    let rep = run(&srv, CHAIN);
    assert_eq!(rep.tag(CHAIN), "PASS", "{}", rep.dump());
    assert!(rep.detail(CHAIN).contains("count at 2"), "a pause was taken for the end: {}", rep.dump());
    assert_cleaned(&state, &rep);
}

#[test]
fn reads_refused_429_are_inconclusive() {
    let state: Arc<Mutex<Hooks>> = Arc::default();
    let srv = hook_server(Chain::Throttled, HOOK_FEATURES, state.clone());
    let rep = run(&srv, CHAIN);
    assert_skip_names(&rep, CHAIN, "429");
    assert_cleaned(&state, &rep);
}

#[test]
fn a_chain_still_growing_slowly_at_the_deadline_is_inconclusive() {
    let state: Arc<Mutex<Hooks>> = Arc::default();
    let srv = hook_server(Chain::Slow, HOOK_FEATURES, state.clone());
    let rep = run(&srv, CHAIN);
    assert_skip_names(&rep, CHAIN, "count");
    assert_cleaned(&state, &rep);
}

#[test]
fn a_hook_chain_without_a_bound_fails_and_removes_its_hook() {
    for (mode, words) in [(Chain::Unbounded, &["chain", "settle", "bound"][..]), (Chain::Wedged, &["503"])] {
        let state: Arc<Mutex<Hooks>> = Arc::default();
        let srv = hook_server(mode, HOOK_FEATURES, state.clone());
        let rep = run(&srv, CHAIN);
        assert_fail_naming(&rep, CHAIN, words, &format!("{mode:?}"));
        assert_cleaned(&state, &rep);
    }
}

#[test]
fn a_hook_that_never_fires_skips_the_chain_check() {
    let state: Arc<Mutex<Hooks>> = Arc::default();
    let srv = hook_server(Chain::Never, HOOK_FEATURES, state.clone());
    let rep = run(&srv, CHAIN);
    assert_skip_names(&rep, CHAIN, "fire");
    assert_cleaned(&state, &rep);
}

#[test]
fn the_chain_check_skips_without_lifecycle_hooks() {
    let srv = hook_server(Chain::Bounded(1), &["source-languages", "data-plane"], Arc::default());
    assert_skip_names(&run(&srv, CHAIN), CHAIN, "lifecycle-hooks");
}

#[test]
fn the_chain_check_skips_without_the_reference_profile() {
    let features = &["lifecycle-hooks", "source-languages", "object-data-access", "data-plane"];
    let state: Arc<Mutex<Hooks>> = Arc::default();
    let srv = hook_server(Chain::Bounded(1), features, state.clone());
    assert_skip_names(&run(&srv, CHAIN), CHAIN, "verb-reference-deployment");
    assert_eq!(state.lock().unwrap().ever_deployed, 0);
}

// ---- OPT/IDEM-ASYNC ----------------------------------------------------------------------------

const IDEM: &str = "OPT/IDEM-ASYNC";
const IDEM_FEATURES: &[&str] = &[
    "idempotency-key",
    "async-operations",
    "source-languages",
    "object-data-access",
    "data-plane",
    "verb-reference-deployment",
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Retry {
    /// Replays the first `202`, whatever the repeat's body.
    Replays,
    /// The same, but refuses another body with `422`.
    Refuses422,
    /// The same, but answers the first repeat `409 request-in-flight`.
    InFlightOnce,
    /// Names a new operation for a repeat, holding the first result without running the action again.
    NewOperationSameResult,
    /// Ignores the preference and answers synchronously.
    Synchronous,
    NewOperation,
    RunsTwice,
    RunsOtherBody,
    /// The operation reports a string holding JSON; a repeat answers `200` with that JSON.
    ReplaysAs200,
    /// A repeat answers `200` with another count, though the action did not run again.
    ReplaysAnother200,
    /// The operation reads once and then `404`; repeats answer the same `202`.
    Evicted,
    /// The same, but another body runs the action again.
    EvictedRunsOtherBody,
    /// A repeat names an operation that does not exist.
    UnknownOperation,
    /// The operation reads `404` from the first read; repeats answer the same `202`.
    FirstEvicted,
    /// The same, and each repeat runs the action again.
    FirstEvictedRunsAgain,
    /// The same, and nothing ever runs.
    Lost,
    /// A repeat names a new operation with another result, though the action did not run again.
    OtherOperationResult,
    /// A repeat is answered with this status, nothing run.
    RepeatRefused(u16),
    /// A repeat runs the action again and is then answered `503`.
    RunsThenRefused,
    /// The first start is answered `429`.
    StartRefused,
    /// The operation read is answered `503`.
    PollBusy,
    /// The operation never finishes.
    Unfinished,
    /// The same, and each read of it takes half a second.
    SlowUnfinished,
    /// The action runs, and the operation ends in an error of this status.
    FailedOperation(u16),
    /// The operation ends in `503`, and each repeat runs the action again.
    FailedThenRunsAgain,
    /// The operation ends in `503` with nothing run.
    FailedUnrun,
    /// The object read is answered with this status once the action has run.
    CountRefused(u16),
    /// The first operation reads `404`; each repeat names a new one with its own result.
    FirstGoneThenDiffer,
    /// The same, with one result between them.
    FirstGoneThenSame,
}

#[derive(Default)]
struct Ops {
    /// Verb route to the property its source writes.
    props: BTreeMap<String, String>,
    /// Object path to its counter.
    counts: BTreeMap<String, (String, u64)>,
    /// Objects written over the data plane.
    objects: BTreeSet<String>,
    /// (route, principal, key) to the request body and operation.
    keys: BTreeMap<(String, String, String), (Vec<u8>, usize)>,
    results: Vec<Value>,
    /// Reads of each operation.
    reads: BTreeMap<usize, u32>,
    busy_sent: bool,
}

impl Ops {
    fn execute(&mut self, route: &str) -> Value {
        let object = route.split(':').next().unwrap_or("").to_string();
        let prop = self.props.iter().find(|(r, _)| serves(r, route)).map(|(_, p)| p.clone());
        let slot = self.counts.entry(object).or_insert_with(|| (prop.unwrap_or_else(|| "n".into()), 0));
        slot.1 += 1;
        json!({"count": slot.1})
    }
    fn start(&mut self, route: &str) -> usize {
        let out = self.execute(route);
        self.results.push(out);
        self.results.len()
    }
}

fn accepted(op: usize) -> Reply {
    Reply::located(202, &format!("/operations/{op}"), json!({"name": format!("operations/{op}"), "done": false}))
}

fn idem_server(mode: Retry, features: &'static [&'static str], log: Log) -> stub::Stub {
    let state: Mutex<Ops> = Mutex::default();
    serve(move |req: &Req| {
        note(&log, req);
        let mut st = state.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            return Reply::json(200, features_doc(features, vec![]));
        }
        let op = req.path().strip_prefix("/act/operations/").or_else(|| req.path().strip_prefix("/operations/"));
        if let Some(n) = op.and_then(|n| n.parse::<usize>().ok()) {
            let reads = st.reads.entry(n).or_default();
            *reads += 1;
            let evicted = *reads > 1 && matches!(mode, Retry::Evicted | Retry::EvictedRunsOtherBody)
                || matches!(mode, Retry::FirstEvicted | Retry::FirstEvictedRunsAgain)
                || n == 1 && matches!(mode, Retry::FirstGoneThenDiffer | Retry::FirstGoneThenSame);
            let name = format!("operations/{n}");
            let failed = match mode {
                Retry::FailedOperation(status) => Some(status),
                Retry::FailedThenRunsAgain | Retry::FailedUnrun => Some(503),
                _ => None,
            };
            if mode == Retry::SlowUnfinished {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            return match st.results.get(n.wrapping_sub(1)) {
                _ if mode == Retry::PollBusy => problem(503, "unavailable", "busy"),
                Some(_) if matches!(mode, Retry::Unfinished | Retry::SlowUnfinished) => {
                    Reply::json(200, json!({"name": name, "done": false}))
                }
                Some(_) if failed.is_some() => {
                    let error = json!({"title": "no capacity", "status": failed, "restact_code": "unavailable"});
                    Reply::json(200, json!({"name": name, "done": true, "error": error}))
                }
                Some(r) if !evicted => Reply::json(200, json!({"name": name, "done": true, "result": r})),
                _ => not_found(),
            };
        }
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let route = req.query("verb").unwrap_or_default();
            let replaced = st.props.insert(route, written_prop(&req.body).unwrap_or_else(|| "n".into())).is_some();
            return Reply::empty(if replaced { 200 } else { 201 });
        }
        let Some(path) = act_path(req) else { return not_found() };
        if path.ends_with("/props") {
            return if req.method == "OPTIONS" { props_options() } else { Reply::empty(204) };
        }
        if !path.contains(':') {
            return match (req.method.as_str(), st.counts.get(&path)) {
                ("GET", Some((prop, n))) => match mode {
                    Retry::CountRefused(status) => problem(status, "unavailable", "busy"),
                    _ => Reply::json(200, json!({ prop.as_str(): n.to_string() })),
                },
                ("GET", None) if st.objects.contains(&path) => Reply::json(200, json!({"k": "v"})),
                ("GET", None) => not_found(),
                ("PUT", _) => {
                    st.objects.insert(path);
                    Reply::empty(204)
                }
                _ => Reply::empty(204),
            };
        }
        if req.method != "POST" {
            return Reply::empty(204);
        }
        let principal = req.header("authorization").unwrap_or("").to_string();
        let background =
            mode != Retry::Synchronous && req.header("prefer").is_some_and(|p| p.contains("respond-async"));
        if !background {
            return Reply::json(200, st.execute(&path));
        }
        let key = req.header("idempotency-key").map(|k| (path.clone(), principal, k.to_string()));
        let prior = key.as_ref().and_then(|k| st.keys.get(k).cloned());
        let op = match prior {
            None if mode == Retry::StartRefused => return problem(429, "quota", "too many requests"),
            None if mode == Retry::Lost => 1,
            None if mode == Retry::FailedUnrun => {
                st.results.push(Value::Null);
                st.results.len()
            }
            None => {
                let op = st.start(&path);
                if mode == Retry::ReplaysAs200 {
                    st.results[op - 1] = Value::String(st.results[op - 1].to_string());
                }
                op
            }
            Some((body, op)) => match mode {
                Retry::ReplaysAs200 => {
                    let text = st.results[op - 1].as_str().unwrap_or_default();
                    return Reply::json(200, serde_json::from_str(text).unwrap_or_default());
                }
                Retry::ReplaysAnother200 => return Reply::json(200, json!({"count": 99})),
                Retry::EvictedRunsOtherBody if body != req.body => {
                    st.execute(&path);
                    return accepted(op);
                }
                Retry::UnknownOperation => return accepted(999),
                Retry::RepeatRefused(status) => return problem(status, "unavailable", "try later"),
                Retry::RunsThenRefused => {
                    st.execute(&path);
                    return problem(503, "unavailable", "try later");
                }
                Retry::Refuses422 if body != req.body => {
                    return problem(422, "invalid-input", "the key was used with another body")
                }
                Retry::InFlightOnce if !st.busy_sent => {
                    st.busy_sent = true;
                    return problem(409, "request-in-flight", "still running").with_header("retry-after", "1");
                }
                Retry::NewOperation => return accepted(st.start(&path)),
                Retry::FirstGoneThenDiffer => {
                    let own = json!({"count": 90 + st.results.len()});
                    st.results.push(own);
                    return accepted(st.results.len());
                }
                Retry::NewOperationSameResult | Retry::FirstGoneThenSame => {
                    let same = st.results[op - 1].clone();
                    st.results.push(same);
                    return accepted(st.results.len());
                }
                Retry::OtherOperationResult => {
                    st.results.push(json!({"count": 99}));
                    return accepted(st.results.len());
                }
                Retry::RunsTwice | Retry::FirstEvictedRunsAgain | Retry::FailedThenRunsAgain => {
                    st.execute(&path);
                    return accepted(op);
                }
                Retry::RunsOtherBody if body != req.body => return accepted(st.start(&path)),
                _ => return accepted(op),
            },
        };
        if let Some(k) = key {
            st.keys.insert(k, (req.body.clone(), op));
        }
        accepted(op)
    })
}

#[test]
fn idempotency_stubs_differ_only_in_the_fault() {
    let h: &[(&str, &str)] = &[ALICE, ("prefer", "respond-async"), ("idempotency-key", "k")];
    let steps: &[Step] = &[
        ("POST", "/act/c/1:bump", h, "a"),
        ("POST", "/act/c/1:bump", h, "a"),
        ("GET", "/act/c/1", &[], ""),
        ("POST", "/act/c/1:bump", h, "b"),
        ("GET", "/act/c/1", &[], ""),
    ];
    for (mode, want) in [
        (Retry::Replays, vec![]),
        (Retry::Refuses422, vec![3]),
        (Retry::InFlightOnce, vec![1]),
        (Retry::NewOperationSameResult, vec![1, 3]),
        (Retry::NewOperation, vec![1, 2, 3, 4]),
        (Retry::RunsTwice, vec![2, 4]),
        (Retry::RunsOtherBody, vec![3, 4]),
    ] {
        let good = idem_server(Retry::Replays, IDEM_FEATURES, Log::default());
        let other = idem_server(mode, IDEM_FEATURES, Log::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn a_keyed_async_repeat_that_replays_or_refuses_passes() {
    for mode in [Retry::Replays, Retry::Refuses422, Retry::InFlightOnce, Retry::NewOperationSameResult] {
        let log = Log::default();
        let srv = idem_server(mode, IDEM_FEATURES, log.clone());
        let rep = run(&srv, IDEM);
        assert_eq!(rep.tag(IDEM), "PASS", "{mode:?}: {}", rep.dump());
        assert!(logged(&log, "POST", ":"), "the check invoked nothing: {:?}", log.lock().unwrap());
    }
}

#[test]
fn a_keyed_async_repeat_that_starts_or_runs_again_fails() {
    for (mode, words) in [
        (Retry::NewOperation, &["operation"][..]),
        (Retry::RunsTwice, &["twice", "again", "ran", "count"]),
        (Retry::RunsOtherBody, &["operation", "body", "payload"]),
    ] {
        let srv = idem_server(mode, IDEM_FEATURES, Log::default());
        assert_fail_naming(&run(&srv, IDEM), IDEM, words, &format!("{mode:?}"));
    }
}

#[test]
fn the_new_idempotency_stubs_differ_only_in_the_fault() {
    let h: &[(&str, &str)] = &[ALICE, ("prefer", "respond-async"), ("idempotency-key", "k")];
    let steps: &[Step] = &[
        ("POST", "/act/c/1:bump", h, "a"),
        ("GET", "/operations/1", &[ALICE], ""),
        ("POST", "/act/c/1:bump", h, "a"),
        ("GET", "/operations/1", &[ALICE], ""),
        ("GET", "/act/c/1", &[], ""),
        ("POST", "/act/c/1:bump", h, "b"),
        ("GET", "/act/c/1", &[], ""),
    ];
    for (mode, want) in [
        (Retry::ReplaysAs200, vec![1, 2, 3, 5]),
        (Retry::ReplaysAnother200, vec![2, 5]),
        (Retry::Evicted, vec![3]),
        (Retry::EvictedRunsOtherBody, vec![3, 6]),
        (Retry::UnknownOperation, vec![2, 5]),
        (Retry::FirstEvicted, vec![1, 3]),
        (Retry::FirstEvictedRunsAgain, vec![1, 3, 4, 6]),
        (Retry::Lost, vec![1, 3, 4, 6]),
        (Retry::OtherOperationResult, vec![2, 5]),
        (Retry::RepeatRefused(503), vec![2, 5]),
        (Retry::RunsThenRefused, vec![2, 4, 5, 6]),
        (Retry::StartRefused, vec![0, 1, 2, 3, 4, 5, 6]),
        (Retry::PollBusy, vec![1, 3]),
        (Retry::Unfinished, vec![1, 3]),
        (Retry::SlowUnfinished, vec![1, 3]),
        (Retry::FailedOperation(503), vec![1, 3]),
        (Retry::FailedThenRunsAgain, vec![1, 3, 4, 6]),
        (Retry::FailedUnrun, vec![1, 3, 4, 6]),
        (Retry::CountRefused(503), vec![4, 6]),
        (Retry::FirstGoneThenDiffer, vec![1, 2, 3, 5]),
        (Retry::FirstGoneThenSame, vec![1, 2, 3, 5]),
    ] {
        let good = idem_server(Retry::Replays, IDEM_FEATURES, Log::default());
        let other = idem_server(mode, IDEM_FEATURES, Log::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn a_replay_in_another_result_form_passes() {
    let srv = idem_server(Retry::ReplaysAs200, IDEM_FEATURES, Log::default());
    let rep = run(&srv, IDEM);
    assert_eq!(rep.tag(IDEM), "PASS", "{}", rep.dump());
}

#[test]
fn a_direct_200_that_differs_from_the_operation_is_inconclusive() {
    let srv = idem_server(Retry::ReplaysAnother200, IDEM_FEATURES, Log::default());
    assert_skip_names(&run(&srv, IDEM), IDEM, "200");
}

#[test]
fn another_operation_with_another_result_fails() {
    let srv = idem_server(Retry::OtherOperationResult, IDEM_FEATURES, Log::default());
    assert_fail_naming(&run(&srv, IDEM), IDEM, &["original"], "OtherOperationResult");
}

#[test]
fn a_start_whose_operation_is_already_gone_is_inconclusive() {
    for mode in [Retry::FirstEvicted, Retry::Lost] {
        let srv = idem_server(mode, IDEM_FEATURES, Log::default());
        assert_skip_names(&run(&srv, IDEM), IDEM, "404");
    }
}

#[test]
fn an_operation_that_ends_in_a_capacity_error_is_inconclusive() {
    for (mode, status) in [
        (Retry::FailedOperation(429), "429"),
        (Retry::FailedOperation(503), "503"),
        (Retry::FailedOperation(504), "504"),
        (Retry::FailedUnrun, "503"),
    ] {
        let srv = idem_server(mode, IDEM_FEATURES, Log::default());
        assert_skip_names(&run(&srv, IDEM), IDEM, status);
    }
}

#[test]
fn a_second_run_fails_though_the_operation_ended_in_a_capacity_error() {
    let srv = idem_server(Retry::FailedThenRunsAgain, IDEM_FEATURES, Log::default());
    assert_fail_naming(&run(&srv, IDEM), IDEM, &["count"], "FailedThenRunsAgain");
}

#[test]
fn a_count_that_cannot_be_read_is_inconclusive() {
    for status in [429, 503, 504] {
        let srv = idem_server(Retry::CountRefused(status), IDEM_FEATURES, Log::default());
        assert_skip_names(&run(&srv, IDEM), IDEM, &status.to_string());
    }
}

#[test]
fn repeats_are_held_to_each_other_when_the_start_left_no_result() {
    let srv = idem_server(Retry::FirstGoneThenDiffer, IDEM_FEATURES, Log::default());
    assert_fail_naming(&run(&srv, IDEM), IDEM, &["earlier"], "FirstGoneThenDiffer");
    let srv = idem_server(Retry::FirstGoneThenSame, IDEM_FEATURES, Log::default());
    assert_skip_names(&run(&srv, IDEM), IDEM, "404");
}

#[test]
fn an_operation_is_given_thirty_seconds_however_slowly_it_reads() {
    let srv = idem_server(Retry::SlowUnfinished, IDEM_FEATURES, Log::default());
    let started = std::time::Instant::now();
    assert_skip_names(&run(&srv, IDEM), IDEM, "finish");
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(60), "{took:?}");
}

#[test]
fn a_second_run_fails_though_the_start_left_no_result() {
    let srv = idem_server(Retry::FirstEvictedRunsAgain, IDEM_FEATURES, Log::default());
    assert_fail_naming(&run(&srv, IDEM), IDEM, &["count"], "FirstEvictedRunsAgain");
}

#[test]
fn an_evicted_operation_is_inconclusive() {
    let srv = idem_server(Retry::Evicted, IDEM_FEATURES, Log::default());
    assert_skip_names(&run(&srv, IDEM), IDEM, "evicted");
}

#[test]
fn eviction_hides_neither_a_second_run_nor_an_unknown_operation() {
    for (mode, word) in [(Retry::EvictedRunsOtherBody, "count"), (Retry::UnknownOperation, "404")] {
        let srv = idem_server(mode, IDEM_FEATURES, Log::default());
        assert_fail_naming(&run(&srv, IDEM), IDEM, &[word], &format!("{mode:?}"));
    }
}

#[test]
fn a_refusal_for_want_of_capacity_is_inconclusive() {
    for (mode, status) in [
        (Retry::RepeatRefused(429), "429"),
        (Retry::RepeatRefused(503), "503"),
        (Retry::RepeatRefused(504), "504"),
        (Retry::StartRefused, "429"),
        (Retry::PollBusy, "503"),
    ] {
        let srv = idem_server(mode, IDEM_FEATURES, Log::default());
        assert_skip_names(&run(&srv, IDEM), IDEM, status);
    }
}

#[test]
fn an_operation_still_running_at_the_deadline_is_inconclusive() {
    let srv = idem_server(Retry::Unfinished, IDEM_FEATURES, Log::default());
    assert_skip_names(&run(&srv, IDEM), IDEM, "finish");
}

#[test]
fn a_second_run_fails_even_when_the_repeat_is_refused() {
    let srv = idem_server(Retry::RunsThenRefused, IDEM_FEATURES, Log::default());
    assert_fail_naming(&run(&srv, IDEM), IDEM, &["count", "again"], "RunsThenRefused");
}

#[test]
fn async_idempotency_removes_its_fixtures_on_every_outcome() {
    for mode in [Retry::RunsTwice, Retry::Synchronous, Retry::Replays] {
        let log = Log::default();
        let srv = idem_server(mode, IDEM_FEATURES, log.clone());
        let rep = run(&srv, IDEM);
        assert!(logged(&log, "DELETE", "bump/code"), "{mode:?}: the verb stays: {}", rep.dump());
        assert!(removed_object(&log, "/act/confidem"), "{mode:?}: the object stays: {}", rep.dump());
    }
}

#[test]
fn async_idempotency_skips_without_the_reference_profile() {
    let features = &["idempotency-key", "async-operations", "source-languages", "object-data-access", "data-plane"];
    let log = Log::default();
    let srv = idem_server(Retry::Replays, features, log.clone());
    assert_skip_names(&run(&srv, IDEM), IDEM, "verb-reference-deployment");
    assert!(!logged(&log, "POST", "/act/modules"), "{:?}", log.lock().unwrap());
}

#[test]
fn async_idempotency_skips_a_server_that_answers_synchronously() {
    let srv = idem_server(Retry::Synchronous, IDEM_FEATURES, Log::default());
    assert_skip_names(&run(&srv, IDEM), IDEM, "respond-async");
}

#[test]
fn async_idempotency_skips_without_either_token_or_a_caller() {
    let both: [(&[&str], &str); 2] = [
        (&["async-operations", "source-languages", "verb-reference-deployment"], "idempotency-key"),
        (&["idempotency-key", "source-languages", "verb-reference-deployment"], "async-operations"),
    ];
    for (features, missing) in both {
        let features: &'static [&'static str] = Box::leak(features.to_vec().into_boxed_slice());
        let srv = idem_server(Retry::Replays, features, Log::default());
        assert_skip_names(&run(&srv, IDEM), IDEM, missing);
    }
    let srv = idem_server(Retry::Replays, IDEM_FEATURES, Log::default());
    assert_skip_names(&run_with(&srv, IDEM, false, &[]), IDEM, "TOKEN");
}

// ---- AUTHZ/CASCADE-PARITY ----------------------------------------------------------------------

const PARITY: &str = "AUTHZ/CASCADE-PARITY";
const BINDING_FEATURES: &[&str] = &["object-binding", "code-management", "verb-reference-deployment"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Parity {
    /// A write grant on a verb does not let its holder delete it, and the object stays with it.
    Refused,
    /// A write grant does: the object delete is allowed too.
    Allowed,
    /// The direct delete is refused and the cascade removes the verb anyway.
    Cascades,
    /// The object delete is refused after the verb is gone.
    DropsVerbThenRefuses,
    /// The object delete is refused after the object is gone.
    DropsObjectThenRefuses,
    /// As `Refused`, answering a code delete with `200`.
    RefusedWith200,
    /// A verb's policy takes no `PUT`.
    NoPolicyPut,
    /// A verb's code takes no `DELETE`.
    NoCodeDelete,
}

#[derive(Default)]
struct Tree {
    objects: BTreeMap<String, Value>,
    /// Verb route to its policy.
    verbs: BTreeMap<String, Value>,
    granted: BTreeSet<String>,
    bob_deletes: Vec<(String, u16)>,
}

fn grants(policy: &Value, action: &str) -> bool {
    let named = policy[action].to_string();
    named.contains("bob") || named.contains("public")
}

fn parity_server(mode: Parity, features: &'static [&'static str], state: Arc<Mutex<Tree>>) -> stub::Stub {
    serve(move |req: &Req| {
        let mut st = state.lock().unwrap();
        if req.path() == "/.well-known/restact" {
            let listed = st.verbs.keys().map(|r| entry(r, "action")).collect();
            let mut doc = features_doc(features, listed);
            // The token is only advertised under the strict mode.
            if features.contains(&"object-binding") {
                doc["service"]["objectBinding"] = json!("strict");
            }
            return Reply::json(200, doc);
        }
        let bob = req.header("authorization") == Some("Bearer bob-tok");
        if (req.method.as_str(), req.path()) == ("POST", "/act/modules") {
            let route = req.query("verb").unwrap_or_default();
            if bob && !st.verbs.get(&route).is_some_and(|p| grants(p, "write")) {
                return problem(403, "forbidden", "no write on the verb");
            }
            let replaced = st.verbs.contains_key(&route);
            st.verbs.entry(route).or_insert_with(|| json!({}));
            return Reply::empty(if replaced { 200 } else { 201 });
        }
        let Some(path) = act_path(req) else { return not_found() };
        let property = path.rsplit_once('/').filter(|(r, _)| r.contains(':'));
        if let Some((route, facet @ ("code" | "policy" | "meta"))) = property {
            let Some(policy) = st.verbs.get(route).cloned() else { return not_found() };
            return match (req.method.as_str(), facet) {
                ("OPTIONS", "policy") if !bob => {
                    let allow = match mode {
                        Parity::NoPolicyPut => "GET, HEAD, OPTIONS",
                        _ => "GET, HEAD, PUT, OPTIONS",
                    };
                    Reply::empty(204).with_header("allow", allow)
                }
                ("OPTIONS", "code") if !bob => {
                    let allow = match mode {
                        Parity::NoCodeDelete => "GET, HEAD, PUT, OPTIONS",
                        _ => "GET, HEAD, PUT, DELETE, OPTIONS",
                    };
                    Reply::empty(204).with_header("allow", allow)
                }
                ("PUT", "policy") if !bob => {
                    let v: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                    if grants(&v, "write") {
                        st.granted.insert(route.to_string());
                    }
                    st.verbs.insert(route.to_string(), v);
                    Reply::empty(204)
                }
                ("PUT", "code") if !bob || grants(&policy, "write") => Reply::empty(204),
                ("DELETE", "code") => {
                    let allowed = !bob || (mode == Parity::Allowed && grants(&policy, "write"));
                    if bob {
                        st.bob_deletes.push((path.clone(), if allowed { 204 } else { 403 }));
                    }
                    if !allowed {
                        return problem(403, "forbidden", "no delete on the verb");
                    }
                    st.verbs.remove(route);
                    Reply::empty(if mode == Parity::RefusedWith200 { 200 } else { 204 })
                }
                ("GET", _) if !bob => Reply::json(200, policy),
                _ => problem(403, "forbidden", "not allowed"),
            };
        }
        if path.contains(':') {
            return match st.verbs.contains_key(&path) {
                true => Reply::json(200, json!("ok")),
                false => not_found(),
            };
        }
        match req.method.as_str() {
            "PUT" => {
                let v: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let new = st.objects.insert(path, v).is_none();
                Reply::empty(if new { 201 } else { 204 })
            }
            "GET" => match st.objects.get(&path) {
                Some(v) => Reply::json(200, v.clone()),
                None => not_found(),
            },
            "DELETE" => {
                let Some(object) = st.objects.get(&path).cloned() else { return not_found() };
                if bob && !grants(&object["$policy"], "delete") {
                    return problem(403, "forbidden", "no delete on the object");
                }
                let prefix = format!("{path}:");
                let bound: Vec<String> = st.verbs.keys().filter(|r| r.starts_with(&prefix)).cloned().collect();
                let may = |r: &String| mode == Parity::Allowed && grants(&st.verbs[r], "write");
                let blocked = bob && mode != Parity::Cascades && !bound.iter().all(may);
                if bob {
                    st.bob_deletes.push((path.clone(), if blocked { 403 } else { 204 }));
                }
                if !blocked || mode == Parity::DropsVerbThenRefuses {
                    st.verbs.retain(|r, _| !bound.contains(r));
                }
                if !blocked || mode == Parity::DropsObjectThenRefuses {
                    st.objects.remove(&path);
                }
                if blocked {
                    problem(403, "forbidden", "a bound verb may not be removed")
                } else {
                    Reply::empty(204)
                }
            }
            _ => not_found(),
        }
    })
}

#[test]
fn cascade_stubs_differ_only_in_the_fault() {
    let steps: &[Step] = &[
        ("PUT", "/act/o", &[ALICE], r#"{"$policy":{"read":["public"],"delete":["public"]}}"#),
        ("POST", "/act/modules?verb=o:v&kind=action", &[ALICE], "src"),
        ("PUT", "/act/o:v/policy", &[ALICE], r#"{"write":["owner","bob"]}"#),
        ("DELETE", "/act/o:v/code", &[BOB], ""),
        ("DELETE", "/act/o", &[BOB], ""),
        ("GET", "/act/o", &[ALICE], ""),
        ("GET", "/act/o:v/meta", &[ALICE], ""),
    ];
    for (mode, want) in [
        (Parity::Refused, vec![]),
        (Parity::Allowed, vec![3, 4, 5, 6]),
        (Parity::Cascades, vec![4, 5, 6]),
        (Parity::DropsVerbThenRefuses, vec![6]),
        (Parity::DropsObjectThenRefuses, vec![5]),
    ] {
        let good = parity_server(Parity::Refused, BINDING_FEATURES, Arc::default());
        let other = parity_server(mode, BINDING_FEATURES, Arc::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn the_new_cascade_stubs_differ_only_in_the_fault() {
    let steps: &[Step] = &[
        ("PUT", "/act/o", &[ALICE], "{}"),
        ("POST", "/act/modules?verb=o:v&kind=action", &[ALICE], "src"),
        ("OPTIONS", "/act/o:v/policy", &[ALICE], ""),
        ("OPTIONS", "/act/o:v/code", &[ALICE], ""),
        ("DELETE", "/act/o:v/code", &[ALICE], ""),
    ];
    // `differing` compares statuses and bodies; an `Allow` alone does not show.
    for (mode, want) in
        [(Parity::RefusedWith200, vec![4]), (Parity::NoPolicyPut, vec![]), (Parity::NoCodeDelete, vec![])]
    {
        let good = parity_server(Parity::Refused, BINDING_FEATURES, Arc::default());
        let other = parity_server(mode, BINDING_FEATURES, Arc::default());
        assert_eq!(differing(&good, &other, steps), want, "{mode:?}");
    }
}

#[test]
fn an_owner_delete_answering_200_passes() {
    let srv = parity_server(Parity::RefusedWith200, BINDING_FEATURES, Arc::default());
    let rep = run(&srv, PARITY);
    assert_eq!(rep.tag(PARITY), "PASS", "{}", rep.dump());
}

#[test]
fn cascade_parity_the_server_does_not_offer_is_skipped() {
    for (mode, word) in [(Parity::NoPolicyPut, "PUT"), (Parity::NoCodeDelete, "DELETE")] {
        let state: Arc<Mutex<Tree>> = Arc::default();
        let srv = parity_server(mode, BINDING_FEATURES, state.clone());
        let rep = run(&srv, PARITY);
        assert_skip_names(&rep, PARITY, word);
        let st = state.lock().unwrap();
        assert!(st.objects.is_empty() && st.bob_deletes.is_empty(), "{mode:?}: {:?}\n{}", st.objects, rep.dump());
    }
}

#[test]
fn cascade_parity_removes_its_fixtures_on_every_outcome() {
    for mode in [
        Parity::Refused,
        Parity::Allowed,
        Parity::Cascades,
        Parity::DropsVerbThenRefuses,
        Parity::DropsObjectThenRefuses,
    ] {
        let state: Arc<Mutex<Tree>> = Arc::default();
        let srv = parity_server(mode, BINDING_FEATURES, state.clone());
        let rep = run(&srv, PARITY);
        let st = state.lock().unwrap();
        assert!(
            st.objects.is_empty() && st.verbs.is_empty(),
            "{mode:?} left {:?} {:?}\n{}",
            st.objects,
            st.verbs,
            rep.dump()
        );
    }
}

#[test]
fn a_cascade_refused_like_the_direct_delete_passes() {
    let state: Arc<Mutex<Tree>> = Arc::default();
    let srv = parity_server(Parity::Refused, BINDING_FEATURES, state.clone());
    let rep = run(&srv, PARITY);
    assert_eq!(rep.tag(PARITY), "PASS", "{}", rep.dump());
    assert!(rep.stdout.lines().any(|l| l.contains(PARITY) && l.contains("objects §Object Binding")), "{}", rep.dump());
    let st = state.lock().unwrap();
    assert!(!st.granted.is_empty(), "bob got no write grant on a verb: {}", rep.dump());
    // Both refusals were asked for, the verb first.
    assert!(st.bob_deletes.first().is_some_and(|(p, s)| p.ends_with("/code") && *s == 403), "{:?}", st.bob_deletes);
    assert!(st.bob_deletes.iter().any(|(p, s)| !p.ends_with("/code") && *s == 403), "{:?}", st.bob_deletes);
}

#[test]
fn a_direct_delete_that_is_allowed_is_reported_and_does_not_fail() {
    let state: Arc<Mutex<Tree>> = Arc::default();
    let srv = parity_server(Parity::Allowed, BINDING_FEATURES, state.clone());
    let rep = run(&srv, PARITY);
    assert!(matches!(rep.tag(PARITY), "PASS" | "SKIP"), "{}", rep.dump());
    assert!(rep.stdout.lines().any(|l| l.to_lowercase().contains("delete")), "the check must say so: {}", rep.dump());
    let st = state.lock().unwrap();
    assert!(st.bob_deletes.iter().any(|(p, s)| p.ends_with("/code") && *s == 204), "{:?}", st.bob_deletes);
}

#[test]
fn a_cascade_that_removes_more_than_a_direct_delete_could_fails() {
    for (mode, words) in [
        (Parity::Cascades, &["204", "cascade"][..]),
        (Parity::DropsVerbThenRefuses, &["verb"]),
        (Parity::DropsObjectThenRefuses, &["object"]),
    ] {
        let srv = parity_server(mode, BINDING_FEATURES, Arc::default());
        assert_fail_naming(&run(&srv, PARITY), PARITY, words, &format!("{mode:?}"));
    }
}

#[test]
fn cascade_parity_skips_without_object_binding_or_a_second_caller() {
    let srv = parity_server(Parity::Refused, &["code-management"], Arc::default());
    assert_skip_names(&run(&srv, PARITY), PARITY, "object-binding");
    let srv = parity_server(Parity::Refused, BINDING_FEATURES, Arc::default());
    assert_skip_names(&run_with(&srv, PARITY, false, &[]), PARITY, "TOKEN");
}

// ---- list_objects with and without object-listing ----------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Listing {
    Lists,
    Unsupported,
    WrongCode,
    WrongStatus,
    NotAnError,
}

const REFUSED_WRONGLY: [(Listing, &str); 3] =
    [(Listing::WrongCode, "code"), (Listing::WrongStatus, "status"), (Listing::NotAnError, "no error")];

fn refusal(status: u16, code: &str) -> (bool, Value) {
    (true, json!({"status": status, "restact_code": code}))
}

/// The `list_objects` answer `listing` says: whether it is a tool error, and its structured content.
fn list_answer(listing: Listing, listed: Value) -> (bool, Value) {
    match listing {
        Listing::Lists => (false, listed),
        Listing::Unsupported => refusal(501, "unsupported-feature"),
        Listing::WrongCode => refusal(501, "not-found"),
        Listing::WrongStatus => refusal(400, "unsupported-feature"),
        Listing::NotAnError => (false, refusal(501, "unsupported-feature").1),
    }
}

fn tool_reply((is_error, content): (bool, Value), text: &str) -> Reply {
    let result =
        json!({"isError": is_error, "content": [{"type": "text", "text": text}], "structuredContent": content});
    Reply::json(200, json!({"jsonrpc": "2.0", "id": 1, "result": result}))
}

fn mcp_doc(features: &[&str]) -> Value {
    let mut doc = features_doc(features, vec![]);
    doc["service"]["acceptedSourceLanguages"] = json!(["text/javascript"]);
    doc
}

/// The tool a `tools/call` names and its one argument (empty when it has none).
fn tool_call(req: &Req) -> (String, String) {
    let call: Value = serde_json::from_slice(&req.body).unwrap();
    let arg = call["params"]["arguments"].as_object().and_then(|a| a.values().next()).and_then(Value::as_str);
    (call["params"]["name"].as_str().unwrap().to_string(), arg.unwrap_or("").to_string())
}

/// An MCP facet whose `list_objects` answers as `listing` says; `broken` names a tool that refuses one leading '/'.
fn slash_server(advertised: bool, listing: Listing, broken: &'static str, log: Log) -> stub::Stub {
    let mut features = vec!["mcp-facet", "data-plane", "source-languages"];
    if advertised {
        features.push("object-listing");
    }
    let doc = mcp_doc(&features);
    serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/act/modules") => Reply::json(201, json!({})),
        ("PUT", _) => Reply::empty(204),
        ("POST", "/mcp") => {
            let (tool, name) = tool_call(req);
            log.lock().unwrap().push(format!("{tool} {name}"));
            let answer = if tool == "list_objects" && listing != Listing::Lists {
                list_answer(listing, Value::Null)
            } else if name.starts_with("//") || (tool == broken && name.starts_with('/')) {
                refusal(400, "invalid-input")
            } else {
                (false, json!({"of": name.trim_start_matches('/')}))
            };
            tool_reply(answer, "")
        }
        _ => not_found(),
    })
}

const SLASH: &str = "OPT/LEADSLASH-MCP";

fn slash_run(advertised: bool, listing: Listing, broken: &'static str) -> (stub::Report, Vec<String>) {
    let log = Log::default();
    let srv = slash_server(advertised, listing, broken, log.clone());
    let rep = run(&srv, SLASH);
    let calls = log.lock().unwrap().clone();
    (rep, calls)
}

#[test]
fn leading_slash_tools_pass_with_and_without_a_listing() {
    for (advertised, listing) in [(true, Listing::Lists), (false, Listing::Unsupported)] {
        let (rep, calls) = slash_run(advertised, listing, "");
        assert_eq!(rep.tag(SLASH), "PASS", "advertised {advertised}: {}", rep.dump());
        assert_eq!(calls.contains(&"list_objects /conflsm/a/".to_string()), advertised, "{calls:?}");
        for call in ["get_object /conflsm/a/1", "call_function /conflsm:hi"] {
            assert!(calls.contains(&call.to_string()), "advertised {advertised}: {call} was not sent: {calls:?}");
        }
    }
}

#[test]
fn leading_slash_list_objects_that_does_not_match_the_advertised_listing_fails() {
    assert_fail_naming(&slash_run(true, Listing::Unsupported, "").0, SLASH, &["control: list_objects"], "refused");
    assert_fail_naming(&slash_run(true, Listing::Lists, "list_objects").0, SLASH, &["list_objects: prefix=/"], "slash");
    for (listing, mode) in REFUSED_WRONGLY {
        assert_fail_naming(&slash_run(false, listing, "").0, SLASH, &["501 unsupported-feature"], mode);
    }
}

#[test]
fn the_other_tools_are_held_to_the_leading_slash_without_a_listing() {
    for tool in ["get_object", "call_function"] {
        let (rep, _) = slash_run(false, Listing::Unsupported, tool);
        assert_fail_naming(&rep, SLASH, &[&format!("{tool}: ")], tool);
    }
}

const READONLY: &str = "AUTHZ/DELEG-MCP-READONLY";
const LISTING: &str = "object-listing";
const LISTING_PREFIX: &str = "object-listing-prefix";

/// What the first `list_objects` page holds beside, or instead of, the object asked for.
#[derive(Clone, Copy, PartialEq)]
enum Page {
    Whole,
    /// An object below the prefix that the HTTP listing does not hold.
    Extra,
    /// An object that is not below the prefix.
    Outside,
    /// Nothing, and no further page.
    Missing,
    /// Nothing, and a token for the page that has the object.
    EmptyFirst,
    /// Two objects: one a page on the facet, both at once over HTTP.
    ShortOnFacet,
    /// Two objects: both at once and descending on the facet, one a page over HTTP.
    ShortOverHttp,
    /// Two objects over HTTP, one a page; the facet's second page is empty.
    LacksLater,
    /// The facet's `nextPageToken` is a number.
    NumberToken,
    /// Every facet page holds the object, under a token never used before.
    Repeats,
}

/// The two objects below `prefix` that the paged cases list.
fn pair(prefix: &str) -> [Value; 2] {
    ["o", "p"].map(|n| json!({"path": format!("{prefix}{n}"), "properties": {}}))
}

/// What `GET /act?prefix=` answers for `page`.
fn http_listing(page: Page, prefix: &str, followed: bool) -> Value {
    let [o, p] = pair(prefix);
    match page {
        Page::ShortOnFacet => json!({"objects": [o, p]}),
        Page::ShortOverHttp | Page::LacksLater if followed => json!({"objects": [p]}),
        Page::ShortOverHttp | Page::LacksLater => json!({"objects": [o], "nextPageToken": "h2"}),
        _ => json!({"objects": [o]}),
    }
}

/// A server that refuses every action of a read-only delegated token, unless `action_runs`.
fn readonly_server(tokens: &[&'static str], listing: Listing, page: Page, action_runs: bool, log: Log) -> stub::Stub {
    let mut features = vec!["mcp-facet", "data-plane", "source-languages", "delegated-tokens", "mcp-delegated-tokens"];
    features.extend_from_slice(tokens);
    let (doc, http_prefix) = (mcp_doc(&features), tokens.contains(&LISTING_PREFIX));
    let bound = || json!({"title": "refused", "status": 403, "restact_code": "delegation-bound"});
    let objects = |prefix: &str| json!([{"path": format!("{prefix}o"), "properties": {}}]);
    let no_store = |r: Reply| r.with_header("cache-control", "no-store");
    serve(move |req: &Req| {
        note(&log, req);
        let delegated = req.header("authorization") == Some("Bearer dtok");
        match (req.method.as_str(), req.path()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") => Reply::json(201, json!({})),
            ("POST", "/act/tokens/grants") => no_store(Reply::json(201, json!({"id": "g1"}))),
            ("POST", "/act/tokens/exchange") => Reply::json(200, json!({"access_token": "dtok"})),
            ("DELETE", _) => no_store(Reply::empty(204)),
            ("PUT", _) => Reply::empty(204),
            ("GET", "/act") if http_prefix => {
                let prefix = req.query("prefix").unwrap_or_default();
                Reply::json(200, http_listing(page, &prefix, req.query("pageToken").is_some()))
            }
            ("GET", "/act") => problem(400, "invalid-input", "no such parameter"),
            ("GET", p) if p.ends_with(":fn") => Reply::json(200, json!("plain")),
            ("GET", _) => Reply::json(200, json!({"s": "v"})),
            ("POST", "/mcp") => {
                let (tool, arg) = tool_call(req);
                let answer = match tool.as_str() {
                    "get_object" => (false, json!({"s": "v"})),
                    "list_objects" => {
                        let call: Value = serde_json::from_slice(&req.body).unwrap();
                        let args = &call["params"]["arguments"];
                        let prefix = args["prefix"].as_str().unwrap();
                        let mut listed = json!({"objects": objects(prefix)});
                        match page {
                            Page::Extra => {
                                listed["objects"] = json!([objects(prefix)[0], {"path": format!("{prefix}extra")}])
                            }
                            Page::Outside => listed["objects"] = json!([objects(prefix)[0], {"path": "elsewhere/o"}]),
                            Page::Missing => listed = json!({"objects": []}),
                            Page::EmptyFirst if args["pageToken"] != "two" => {
                                listed = json!({"objects": [], "nextPageToken": "two"});
                            }
                            Page::ShortOnFacet if args["pageToken"] != "two" => {
                                listed = json!({"objects": [pair(prefix)[1]], "nextPageToken": "two"});
                            }
                            Page::ShortOverHttp => {
                                let [o, p] = pair(prefix);
                                listed["objects"] = json!([p, o]);
                            }
                            Page::LacksLater if args["pageToken"] != "two" => listed["nextPageToken"] = json!("two"),
                            Page::LacksLater => listed = json!({"objects": []}),
                            Page::NumberToken => listed["nextPageToken"] = json!(2),
                            Page::Repeats => {
                                let next = format!("{}x", args["pageToken"].as_str().unwrap_or(""));
                                listed["nextPageToken"] = json!(next);
                            }
                            _ => {}
                        }
                        list_answer(listing, listed)
                    }
                    "list_verbs" => (false, json!({"verbs": []})),
                    "call_action" if arg.ends_with(":nope") => refusal(404, "verb-not-deployed"),
                    "call_action" if delegated && action_runs => (false, json!("wrote")),
                    "call_action" if delegated => (true, bound()),
                    "call_action" => refusal(403, "forbidden"),
                    _ => (false, json!("plain")),
                };
                tool_reply(answer, "plain")
            }
            ("POST", _) if delegated => Reply::json(403, bound()),
            _ => not_found(),
        }
    })
}

fn readonly_run(tokens: &[&'static str], listing: Listing, page: Page, action_runs: bool) -> (stub::Report, Log) {
    let log = Log::default();
    let srv = readonly_server(tokens, listing, page, action_runs, log.clone());
    (run(&srv, READONLY), log)
}

#[test]
fn the_read_only_token_check_passes_with_and_without_a_listing() {
    for (tokens, listing, page, http_listing) in [
        (&[LISTING, LISTING_PREFIX][..], Listing::Lists, Page::Whole, true),
        (&[LISTING][..], Listing::Lists, Page::Whole, false),
        (&[LISTING][..], Listing::Lists, Page::EmptyFirst, false),
        (&[][..], Listing::Unsupported, Page::Whole, false),
    ] {
        let (rep, log) = readonly_run(tokens, listing, page, false);
        assert_eq!(rep.tag(READONLY), "PASS", "{tokens:?}: {}", rep.dump());
        assert_eq!(logged(&log, "GET", "/act?prefix="), http_listing, "{tokens:?}");
    }
}

#[test]
fn a_read_only_token_listing_that_does_not_match_what_is_advertised_fails() {
    let fails = |tokens: &[&'static str], listing, page, needle: &str, mode: &str| {
        assert_fail_naming(&readonly_run(tokens, listing, page, false).0, READONLY, &[needle], mode);
    };
    fails(&[LISTING], Listing::Unsupported, Page::Whole, "must list dgmr", "refused");
    fails(&[LISTING], Listing::Lists, Page::Missing, "must list dgmr", "missing");
    fails(&[LISTING], Listing::Lists, Page::Outside, "must list only", "outside");
    fails(&[LISTING, LISTING_PREFIX], Listing::Lists, Page::Extra, "what GET /act", "extra");
    for (listing, mode) in REFUSED_WRONGLY {
        fails(&[], listing, Page::Whole, "501 unsupported-feature", mode);
    }
}

/// Page sizes and order are the server's to choose on each interface.
#[test]
fn a_read_only_token_listing_paged_differently_on_the_two_interfaces_passes() {
    for page in [Page::ShortOnFacet, Page::ShortOverHttp] {
        let (rep, log) = readonly_run(&[LISTING, LISTING_PREFIX], Listing::Lists, page, false);
        assert_eq!(rep.tag(READONLY), "PASS", "{}", rep.dump());
        assert!(logged(&log, "GET", "/act?prefix="), "{}", rep.dump());
    }
}

#[test]
fn a_read_only_token_listing_is_judged_on_its_later_pages() {
    for (page, needle) in
        [(Page::LacksLater, "GET /act"), (Page::NumberToken, "nextPageToken"), (Page::Repeats, "page")]
    {
        let (rep, _) = readonly_run(&[LISTING, LISTING_PREFIX], Listing::Lists, page, false);
        assert_fail_naming(&rep, READONLY, &[needle], needle);
    }
}

#[test]
fn a_read_only_token_that_runs_an_action_fails_with_and_without_a_listing() {
    for (tokens, listing) in [(&[LISTING, LISTING_PREFIX][..], Listing::Lists), (&[][..], Listing::Unsupported)] {
        let (rep, _) = readonly_run(tokens, listing, Page::Whole, true);
        assert_fail_naming(&rep, READONLY, &["the facet's tool error"], "action runs");
    }
}
