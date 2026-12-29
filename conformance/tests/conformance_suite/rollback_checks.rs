//! The checks that build a rollback or a conditional code write, against servers whose entity tags are not
//! hashes, that keep no history or offer no `rollback`, and against servers that break one rule.

use crate::stub::{self, run_conformance, serve, Reply, Req};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::{Arc, Mutex};

const COND: &str = "AUTHZ/COND-VERB-CODE";
const HOOK: &str = "AUTHZ/HOOK-CODE-OWNER-ONLY";
const SCHEMAS: &str = "OPT/VERB-SCHEMAS-01";
const HOOK_PATH: &str = "/act/confhk/{id}:onChange";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Setup {
    Full,
    /// No `verb-history`, so neither `history` nor `rollback`.
    NoHistory,
    /// History is served; the verb has no `rollback` property.
    NoRollback,
    /// `verb-history` is advertised and `rollback` served, but no history.
    HistoryNotServed,
    /// `NoHistory` under `strict` object binding.
    StrictNoHistory,
    /// `NoRollback` under `strict` object binding.
    StrictNoRollback,
    /// The verbs' `code` takes no `PUT`.
    NoCodePut,
    /// The same for `policy`.
    NoPolicyPut,
    /// No `verb-conditional-requests`, no entity tag and no history.
    Bare,
    /// No `verb-conditional-requests` and no entity tag; history is served.
    Untagged,
    /// `Untagged` under `strict` object binding.
    StrictUntagged,
}

impl Setup {
    fn strict(self) -> bool {
        matches!(self, Setup::StrictNoHistory | Setup::StrictNoRollback | Setup::StrictUntagged)
    }

    /// Whether the server advertises `verb-conditional-requests` and sends entity tags.
    fn tagged(self) -> bool {
        !matches!(self, Setup::Bare | Setup::Untagged | Setup::StrictUntagged)
    }

    fn keeps_no_history(self) -> bool {
        matches!(self, Setup::NoHistory | Setup::StrictNoHistory | Setup::Bare)
    }

    fn lacks(self, prop: &str) -> bool {
        match self {
            Setup::Full | Setup::NoCodePut | Setup::NoPolicyPut | Setup::Untagged | Setup::StrictUntagged => false,
            Setup::NoHistory | Setup::StrictNoHistory | Setup::Bare => matches!(prop, "history" | "rollback"),
            Setup::NoRollback | Setup::StrictNoRollback => prop == "rollback",
            Setup::HistoryNotServed => prop == "history",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    DeleteIgnoresIfMatch,
    RollbackIgnoresIfMatch,
    /// Compares `If-Match` with the version being restored, not the current one.
    RollbackMatchesTarget,
    NonOwnerReplacesHook,
    NonOwnerRollsHookBack,
    /// Answers `403` to a write on a hook and stores the code all the same.
    RefusedWriteChangesHook,
    /// The same for the plain verb.
    RefusedWriteChangesControl,
    /// `GET` history is a `200` with no `history` array.
    HistoryWithoutArray,
}

#[derive(Clone)]
struct Version {
    code: Vec<u8>,
    /// Strong and opaque: it says nothing about the content.
    tag: String,
}

struct Verb {
    owner: String,
    writers: Vec<String>,
    current: Version,
    /// Superseded versions, oldest first.
    history: Vec<Version>,
    input: Option<Value>,
    output: Option<Value>,
}

#[derive(Default)]
struct State {
    verbs: BTreeMap<String, Verb>,
    revision: u32,
    /// `<subject> <method> <decoded path> -> <status>`.
    log: Vec<String>,
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": code, "status": status, "restact_code": code, "detail": code}))
    }
}

fn sha_of(code: &[u8]) -> String {
    Sha256::digest(code).iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn is_hook(route: &str) -> bool {
    route.rsplit(':').next().is_some_and(|n| n.starts_with("on"))
}

impl State {
    fn version(&mut self, code: Vec<u8>) -> Version {
        self.revision += 1;
        Version { code, tag: format!("\"v{}\"", self.revision) }
    }

    fn replace(&mut self, route: &str, code: Vec<u8>) {
        let next = self.version(code);
        if let Some(v) = self.verbs.get_mut(route) {
            v.history.push(std::mem::replace(&mut v.current, next));
        }
    }

    fn may_write(&self, route: &str, who: &str, fault: Fault) -> bool {
        self.verbs.get(route).is_some_and(|v| {
            v.owner == who
                || (v.writers.iter().any(|w| w == who) && (!is_hook(route) || fault == Fault::NonOwnerReplacesHook))
        })
    }

    /// A replacement by `PUT` code or redeploy. Under `strict` binding only the owner gets past the object gate.
    fn write_code(&mut self, req: &Req, who: &str, route: &str, on: (Setup, Fault)) -> bool {
        let (setup, fault) = on;
        let owned = self.verbs.get(route).is_some_and(|v| v.owner == who);
        let allowed = self.may_write(route, who, fault) && (owned || !setup.strict());
        let stored_anyway = match fault {
            Fault::RefusedWriteChangesHook => is_hook(route),
            Fault::RefusedWriteChangesControl => !is_hook(route),
            _ => false,
        };
        if allowed || stored_anyway {
            self.replace(route, req.body.clone());
        }
        allowed
    }

    fn deploy(&mut self, req: &Req, who: &str, on: (Setup, Fault)) -> Reply {
        let route = req.query("verb").unwrap_or_default();
        let declared = |key: &str| req.query(key).filter(|s| !s.is_empty()).map(|s| serde_json::from_str(&s));
        let (input, output) = (declared("input_schema"), declared("output_schema"));
        if matches!(output, Some(Ok(Value::Number(_)))) {
            return problem(400, "invalid-input");
        }
        let (input, output) = (input.and_then(Result::ok), output.and_then(Result::ok));
        if self.verbs.contains_key(&route) {
            if !self.write_code(req, who, &route, on) {
                return problem(403, "forbidden");
            }
            if let Some(v) = self.verbs.get_mut(&route) {
                (v.input, v.output) = (input, output);
            }
            return Reply::json(200, json!({}));
        }
        let current = self.version(req.body.clone());
        let owner = who.to_string();
        self.verbs.insert(route, Verb { owner, writers: Vec::new(), current, history: Vec::new(), input, output });
        Reply::json(201, json!({}))
    }

    fn rollback(&mut self, req: &Req, who: &str, route: &str, on: (Setup, Fault)) -> Reply {
        let (setup, fault) = on;
        let writes = self.may_write(route, who, fault)
            || (fault == Fault::NonOwnerRollsHookBack
                && self.verbs.get(route).is_some_and(|v| v.writers.iter().any(|w| w == who)));
        if !writes {
            return problem(403, "forbidden");
        }
        let Some(v) = self.verbs.get(route) else { return problem(404, "not-found") };
        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
        let target = v.history.iter().rev().find(|h| body["sha256"] == sha_of(&h.code).as_str()).cloned();
        let against = match (fault, &target) {
            (Fault::RollbackMatchesTarget, Some(t)) => &t.tag,
            _ => &v.current.tag,
        };
        // A server that sends no tag has none for `If-Match` to match.
        let stale = req.header("if-match").is_some_and(|m| !setup.tagged() || m != against);
        if stale && fault != Fault::RollbackIgnoresIfMatch {
            return problem(412, "precondition-failed");
        }
        let code = match target {
            Some(t) => t.code,
            // A server that ignores the precondition accepts whatever version is named or already current.
            None if body["sha256"] == sha_of(&v.current.code).as_str() => v.current.code.clone(),
            None => return problem(409, "conflict"),
        };
        self.replace(route, code);
        Reply::empty(204)
    }

    fn property(&mut self, req: &Req, who: &str, route: &str, prop: &str, on: (Setup, Fault)) -> Reply {
        let (setup, fault) = on;
        if setup.lacks(prop) || !self.verbs.contains_key(route) {
            return problem(404, "not-found");
        }
        let allow = match prop {
            "policy" if setup == Setup::NoPolicyPut => "GET, HEAD, OPTIONS",
            "policy" => "GET, HEAD, PUT, PATCH, OPTIONS",
            "code" if setup == Setup::NoCodePut => "GET, HEAD, DELETE, OPTIONS",
            "code" => "GET, HEAD, PUT, DELETE, OPTIONS",
            "history" => "GET, HEAD, OPTIONS",
            _ => "POST, OPTIONS",
        };
        if req.method == "OPTIONS" {
            return Reply::empty(204).with_header("allow", allow);
        }
        if req.method == "PUT" && !allow.contains("PUT") {
            return problem(405, "method-not-allowed").with_header("allow", allow);
        }
        if (req.method.as_str(), prop) == ("POST", "rollback") {
            return self.rollback(req, who, route, on);
        }
        if (req.method.as_str(), prop) == ("PUT", "code") {
            if !self.write_code(req, who, route, on) {
                return problem(403, "forbidden");
            }
            return Reply::empty(204);
        }
        let Some(v) = self.verbs.get_mut(route) else { return problem(404, "not-found") };
        match (req.method.as_str(), prop) {
            ("GET", "code") => {
                let got = Reply { content_type: "application/wasm", ..Reply::empty(200) };
                if setup.tagged() {
                    got.with_header("etag", &v.current.tag)
                } else {
                    got
                }
            }
            ("GET", "history") if fault == Fault::HistoryWithoutArray => Reply::json(200, json!({})),
            ("GET", "history") => {
                let entries: Vec<Value> = v.history.iter().rev().map(|h| json!({"sha256": sha_of(&h.code)})).collect();
                Reply::json(200, json!({"sha256": sha_of(&v.current.code), "history": entries}))
            }
            ("GET", "meta") => Reply::json(200, json!({"inputSchema": v.input, "outputSchema": v.output})),
            ("GET", "policy") => {
                let mut write = vec!["owner".to_string()];
                write.extend(v.writers.iter().map(|w| format!("sub:{w}")));
                Reply::json(200, json!({"owner": v.owner, "write": write}))
            }
            ("PUT", "policy") if v.owner == who => {
                let doc: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let subs = doc["write"].as_array().into_iter().flatten().filter_map(Value::as_str);
                v.writers = subs.filter_map(|s| s.strip_prefix("sub:")).map(String::from).collect();
                Reply::empty(204)
            }
            ("DELETE", "code") if v.owner == who => {
                let stale = req.header("if-match").is_some_and(|m| m != v.current.tag);
                if stale && fault != Fault::DeleteIgnoresIfMatch {
                    return problem(412, "precondition-failed");
                }
                self.verbs.remove(route);
                Reply::empty(204)
            }
            _ => problem(403, "forbidden"),
        }
    }

    fn discovery(&self, setup: Setup) -> Reply {
        let mut features =
            vec!["code-management", "lifecycle-hooks", "verb-conditional-requests", "verb-schemas", "verb-history"];
        if setup.keeps_no_history() {
            features.retain(|f| *f != "verb-history");
        }
        if !setup.tagged() {
            features.retain(|f| *f != "verb-conditional-requests");
        }
        let verbs: Vec<Value> = self
            .verbs
            .iter()
            .map(|(route, v)| {
                let mut verb = Map::new();
                verb.insert("name".into(), json!(route.rsplit(':').next()));
                verb.insert("kind".into(), json!("function"));
                if let Some(s) = &v.input {
                    verb.insert("inputSchema".into(), s.clone());
                }
                if let Some(s) = &v.output {
                    verb.insert("outputSchema".into(), s.clone());
                }
                json!({"route": route, "verb": verb})
            })
            .collect();
        let mut service = json!({"version": "0.1", "consistency": "conditional", "defaultCapabilities": {}});
        if setup.strict() {
            features.push("object-binding");
            service["objectBinding"] = json!("strict");
        }
        service["features"] = json!(features);
        Reply::json(200, json!({"service": service, "verbs": verbs}))
    }

    fn answer(&mut self, req: &Req, who: &str, setup: Setup, fault: Fault) -> Reply {
        if req.path() == "/.well-known/restact" {
            return self.discovery(setup);
        }
        let Some(path) = req.path().strip_prefix("/act/").map(stub::percent_decode) else {
            return problem(404, "not-found");
        };
        if (req.method.as_str(), path.as_str()) == ("POST", "modules") {
            return self.deploy(req, who, (setup, fault));
        }
        // The object a deploy is anchored to under `strict` binding.
        if req.method == "PUT" && !path.contains(':') {
            return Reply::empty(201);
        }
        for prop in ["policy", "code", "history", "rollback", "meta"] {
            if let Some(route) = path.strip_suffix(&format!("/{prop}")).filter(|r| r.contains(':')) {
                return self.property(req, who, route, prop, (setup, fault));
            }
        }
        problem(404, "not-found")
    }
}

type Shared = Arc<Mutex<State>>;

fn server(setup: Setup, fault: Fault) -> (stub::Stub, Shared) {
    let state: Shared = Shared::default();
    let seen = state.clone();
    let srv = serve(move |req: &Req| {
        let who = match req.header("authorization") {
            Some("Bearer bob-tok") => "bob",
            _ => "alice",
        };
        let mut s = seen.lock().unwrap();
        let reply = s.answer(req, who, setup, fault);
        s.log.push(format!("{who} {} {} -> {}", req.method, stub::percent_decode(req.path()), reply.status));
        reply
    });
    (srv, state)
}

fn run(srv: &stub::Stub, only: &str) -> stub::Report {
    let dir = tempfile::tempdir().unwrap();
    // Different bytes, so the rollback target is not the code already in place.
    let fixture = |name: &str, bytes: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, bytes).unwrap();
        p.to_string_lossy().into_owned()
    };
    let (demo, wc) = (fixture("demo.wasm", "demo"), fixture("wc.wasm", "word-count"));
    run_conformance(
        &srv.base,
        &[
            ("RESTACT_FIX_DEMO", demo.as_str()),
            ("RESTACT_FIX_WC", wc.as_str()),
            ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
            ("RESTACT_CONFORMANCE_ONLY", only),
            ("RESTACT_CONFORMANCE_TOKEN", "alice-tok"),
            ("RESTACT_TOKEN_ALICE", "alice-tok"),
            ("RESTACT_TOKEN_BOB", "bob-tok"),
        ],
    )
}

#[track_caller]
fn assert_logged(state: &Shared, line: &str) {
    let log = state.lock().unwrap().log.clone();
    assert!(log.iter().any(|l| l == line), "never happened: {line}\n{}", log.join("\n"));
}

/// `id` fails for `fault` with the wanted status in its note, and the request the fault acts on was accepted.
#[track_caller]
fn assert_caught(setup: Setup, fault: Fault, id: &str, wanted: &str, hit: &str) {
    let (srv, state) = server(setup, fault);
    let rep = run(&srv, id);
    assert_eq!(rep.tag(id), "FAIL", "{setup:?} {fault:?}: {}", rep.dump());
    assert!(rep.detail(id).contains(wanted), "{setup:?} {fault:?}: note lacks '{wanted}': {}", rep.dump());
    assert_logged(&state, hit);
}

#[test]
fn entity_tags_that_are_not_hashes_pass() {
    let (srv, state) = server(Setup::Full, Fault::None);
    let rep = run(&srv, &[COND, HOOK, SCHEMAS].join(","));
    for id in [COND, HOOK, SCHEMAS] {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
    }
    assert_logged(&state, "alice GET /act/conf:cvc/history -> 200");
    assert_logged(&state, "alice POST /act/conf:cvc/rollback -> 204");
    assert_logged(&state, &format!("alice POST {HOOK_PATH}/rollback -> 204"));
    assert_logged(&state, "alice POST /act/confschema:v/rollback -> 204");
}

#[test]
fn without_verb_history_only_the_rollback_is_left_out() {
    let (srv, state) = server(Setup::NoHistory, Fault::None);
    let rep = run(&srv, &[COND, HOOK].join(","));
    assert_eq!(rep.tag(COND), "PASS", "{}", rep.dump());
    assert!(rep.detail(COND).contains("verb-history"), "the note must name the token: {}", rep.dump());
    assert_eq!(rep.tag(HOOK), "PASS", "{}", rep.dump());
    assert!(rep.detail(HOOK).contains("verb-history"), "the note must name what is missing: {}", rep.dump());
    assert_logged(&state, "alice DELETE /act/conf:cvc/code -> 412");
    assert_logged(&state, "alice DELETE /act/conf:cvc/code -> 204");
    assert_logged(&state, &format!("bob PUT {HOOK_PATH}/code -> 403"));
    assert_logged(&state, "bob POST /act/modules -> 403");
    assert_logged(&state, &format!("alice PUT {HOOK_PATH}/code -> 204"));
    assert_logged(&state, "bob PUT /act/conf:hkctl/code -> 204");
}

#[test]
fn without_a_rollback_property_only_the_rollback_is_left_out() {
    let (srv, state) = server(Setup::NoRollback, Fault::None);
    let rep = run(&srv, &[COND, HOOK, SCHEMAS].join(","));
    for id in [COND, HOOK] {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("rollback"), "{id}: the note must name rollback: {}", rep.dump());
    }
    assert_eq!(rep.tag(SCHEMAS), "PASS", "{}", rep.dump());
    assert!(rep.detail(SCHEMAS).contains("rollback"), "the note must name rollback: {}", rep.dump());
    assert_logged(&state, "alice DELETE /act/conf:cvc/code -> 412");
    assert_logged(&state, "alice DELETE /act/conf:cvc/code -> 204");
    assert_logged(&state, &format!("bob PUT {HOOK_PATH}/code -> 403"));
    assert_logged(&state, "bob POST /act/modules -> 403");
    assert_logged(&state, &format!("alice PUT {HOOK_PATH}/code -> 204"));
}

#[test]
fn a_delete_that_ignores_if_match_fails() {
    let hit = "alice DELETE /act/conf:cvc/code -> 204";
    assert_caught(Setup::Full, Fault::DeleteIgnoresIfMatch, COND, "wanted 412", hit);
}

#[test]
fn a_delete_that_ignores_if_match_fails_without_verb_history() {
    let hit = "alice DELETE /act/conf:cvc/code -> 204";
    assert_caught(Setup::NoHistory, Fault::DeleteIgnoresIfMatch, COND, "wanted 412", hit);
}

#[test]
fn a_rollback_that_ignores_if_match_fails() {
    let hit = "alice POST /act/conf:cvc/rollback -> 204";
    assert_caught(Setup::Full, Fault::RollbackIgnoresIfMatch, COND, "wanted 412", hit);
}

#[test]
fn a_rollback_that_compares_with_the_target_fails() {
    let hit = "alice POST /act/conf:cvc/rollback -> 204";
    assert_caught(Setup::Full, Fault::RollbackMatchesTarget, COND, "wanted 412", hit);
}

#[test]
fn a_non_owner_who_replaces_a_hooks_code_fails() {
    let hit = format!("bob PUT {HOOK_PATH}/code -> 204");
    assert_caught(Setup::Full, Fault::NonOwnerReplacesHook, HOOK, "wanted 403", &hit);
}

#[test]
fn a_non_owner_who_replaces_a_hooks_code_fails_without_rollback() {
    let hit = format!("bob PUT {HOOK_PATH}/code -> 204");
    assert_caught(Setup::NoRollback, Fault::NonOwnerReplacesHook, HOOK, "wanted 403", &hit);
}

#[test]
fn a_non_owner_who_replaces_a_hooks_code_fails_without_verb_history() {
    let hit = format!("bob PUT {HOOK_PATH}/code -> 204");
    assert_caught(Setup::NoHistory, Fault::NonOwnerReplacesHook, HOOK, "wanted 403", &hit);
}

#[test]
fn advertised_history_that_is_not_served_fails() {
    let (srv, state) = server(Setup::HistoryNotServed, Fault::None);
    let rep = run(&srv, &[COND, HOOK, SCHEMAS].join(","));
    for id in [COND, HOOK, SCHEMAS] {
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("history"), "{id}: the note must name history: {}", rep.dump());
    }
    let log = state.lock().unwrap().log.clone();
    for route in ["/act/conf:cvc", HOOK_PATH, "/act/confschema:v"] {
        let refused = format!("{route}/history -> 404");
        assert!(log.iter().any(|l| l.ends_with(&refused)), "never happened: {refused}\n{}", log.join("\n"));
    }
}

/// Under `strict` binding only the rollback tells the hook rule from the object gate.
#[test]
fn a_strict_server_without_rollback_skips_the_hook_check() {
    for (setup, named) in [(Setup::StrictNoHistory, "verb-history"), (Setup::StrictNoRollback, "rollback")] {
        let (srv, _) = server(setup, Fault::None);
        let rep = run(&srv, HOOK);
        assert_eq!(rep.tag(HOOK), "SKIP", "{setup:?}: {}", rep.dump());
        assert!(rep.detail(HOOK).contains(named), "{setup:?}: {}", rep.dump());
    }
}

/// Such a server lets no one replace a verb's code or policy in place, so there is nothing to refuse.
#[test]
fn a_server_whose_verbs_take_no_put_skips_the_hook_check() {
    for (setup, prop) in [(Setup::NoCodePut, "code"), (Setup::NoPolicyPut, "policy")] {
        let (srv, state) = server(setup, Fault::None);
        let rep = run(&srv, HOOK);
        assert_eq!(rep.tag(HOOK), "SKIP", "{setup:?}: {}", rep.dump());
        let detail = rep.detail(HOOK);
        assert!(detail.contains("PUT") && detail.contains(prop), "{setup:?}: {}", rep.dump());
        assert_logged(&state, &format!("alice OPTIONS {HOOK_PATH}/{prop} -> 204"));
    }
}

#[test]
fn without_tags_or_history_the_hook_refusals_are_still_judged() {
    let (srv, state) = server(Setup::Bare, Fault::None);
    let rep = run(&srv, HOOK);
    assert_eq!(rep.tag(HOOK), "PASS", "{}", rep.dump());
    assert!(rep.detail(HOOK).contains("compar"), "the note must say the comparison was left out: {}", rep.dump());
    assert_logged(&state, &format!("bob PUT {HOOK_PATH}/code -> 403"));
    assert_logged(&state, "bob POST /act/modules -> 403");
}

#[test]
fn a_non_owner_who_replaces_a_hooks_code_fails_without_tags_or_history() {
    let hit = format!("bob PUT {HOOK_PATH}/code -> 204");
    assert_caught(Setup::Bare, Fault::NonOwnerReplacesHook, HOOK, "wanted 403", &hit);
}

#[test]
fn without_entity_tags_the_history_serves_instead() {
    let (srv, state) = server(Setup::Untagged, Fault::None);
    let rep = run(&srv, &[HOOK, SCHEMAS].join(","));
    for id in [HOOK, SCHEMAS] {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
    }
    assert_logged(&state, &format!("bob PUT {HOOK_PATH}/code -> 403"));
    assert_logged(&state, "alice POST /act/confschema:v/rollback -> 204");
}

#[test]
fn a_coupled_server_without_entity_tags_passes_the_hook_check() {
    let (srv, state) = server(Setup::StrictUntagged, Fault::None);
    let rep = run(&srv, HOOK);
    assert_eq!(rep.tag(HOOK), "PASS", "{}", rep.dump());
    assert_logged(&state, "bob PUT /act/conf:hkctl/code -> 403");
}

/// With tags and with a history only, the code is compared and not only the status.
#[test]
fn a_refused_write_that_changes_a_hooks_code_fails() {
    let hit = format!("bob PUT {HOOK_PATH}/code -> 403");
    for setup in [Setup::Full, Setup::Untagged] {
        assert_caught(setup, Fault::RefusedWriteChangesHook, HOOK, "changed", &hit);
    }
}

#[test]
fn a_refused_write_that_changes_the_controls_code_fails() {
    let hit = "bob PUT /act/conf:hkctl/code -> 403";
    assert_caught(Setup::StrictUntagged, Fault::RefusedWriteChangesControl, HOOK, "changed the control", hit);
}

#[test]
fn a_history_without_a_history_array_fails() {
    for setup in [Setup::Full, Setup::NoRollback] {
        let (srv, state) = server(setup, Fault::HistoryWithoutArray);
        let rep = run(&srv, &[COND, HOOK, SCHEMAS].join(","));
        for id in [COND, HOOK, SCHEMAS] {
            assert_eq!(rep.tag(id), "FAIL", "{setup:?}: {id}: {}", rep.dump());
            assert!(rep.detail(id).contains("history"), "{setup:?}: {id}: {}", rep.dump());
        }
        assert_logged(&state, "alice GET /act/conf:cvc/history -> 200");
    }
}

#[test]
fn a_non_owner_who_rolls_a_hook_back_fails() {
    let hit = format!("bob POST {HOOK_PATH}/rollback -> 204");
    assert_caught(Setup::Full, Fault::NonOwnerRollsHookBack, HOOK, "wanted 403", &hit);
}
