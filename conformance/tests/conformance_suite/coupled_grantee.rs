//! The grantee checks on a server with `strict` object binding, where a non-owner of the object may roll a verb back
//! but not redeploy it. A small stateful server keeps the rules; each other one differs from it in one fault.

use crate::stub::{self, run_conformance, serve, Reply, Req};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const GRANTEE: &str = "AUTHZ/REDEPLOY-GRANTEE";
const OWNED: &str = "OPT/VERB-OWNED-04";
const MANAGE: &str = "AUTHZ/REDEPLOY-MANAGE-403";
const ALL: [&str; 3] = [GRANTEE, OWNED, MANAGE];
const FEATURES: &[&str] =
    &["code-management", "object-binding", "object-policy", "verb-history", "verb-owned-by-caller"];

const Q_ROLLBACK_EXEMPT: &str = "the server MUST exempt rollback from the ancestor-ownership requirement";
const Q_ROLLBACK_KEEPS: &str = "A rollback MUST NOT change the verb's owner or policy";
const Q_ROLLBACK_WRITES: &str = "A rollback is a write by the principal that requests it";
const Q_DEPLOY_SETS: &str = "A deployment through any interface sets the code and every declaration it makes";
const Q_MANAGE_POLICY: &str = "`write`, `execute` and `manage` (changing policy)";
const Q_MANAGE_DELETE: &str = "`manage` (`DELETE`)";
const Q_ROLLBACK_RESTORES: &str = "A rollback restores a verb's code";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    RollbackChangesPolicy,
    RollbackChangesOwner,
    RollbackRefused,
    /// The rollback does not count as the grantee's write.
    MarkerStaysTrue,
    /// The owner's redeployment does not count as hers.
    MarkerStaysFalse,
    PolicyWriteAccepted,
    DeleteAccepted,
    /// Answers `403` and stores the policy all the same.
    RefusedPolicyStored,
    /// Answers the rollback `204` and leaves the code as it was.
    RollbackRestoresNothing,
    /// The verb property is not exposed, or `code` takes no `PUT`.
    NoRollback,
    NoHistory,
    NoCodePut,
    /// `GET …/code` sends no entity tag.
    NoCodeTag,
    /// Answers `500` to `OPTIONS` on `rollback`.
    RollbackOptionsBroken,
}

struct Verb {
    policy: Map<String, Value>,
    code: Vec<u8>,
    /// Superseded versions, oldest first.
    history: Vec<Vec<u8>>,
    code_by: String,
}

#[derive(Default)]
struct State {
    /// Path to owner and document.
    objects: BTreeMap<String, (String, Map<String, Value>)>,
    verbs: BTreeMap<String, Verb>,
    /// `<subject> <method> <path> -> <status>`.
    log: Vec<String>,
}

fn problem(status: u16, code: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": "refused", "status": status, "restact_code": code, "detail": "refused"}))
    }
}

/// The SHA-256 stand-in that `history` reports and `rollback` matches.
fn tag_of(code: &[u8]) -> String {
    let h = code.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3));
    format!("{h:016x}").repeat(4)
}

/// The literal segments of a verb route before its first wildcard.
fn anchor_of(route: &str) -> String {
    let obj = route.rsplit_once(':').map_or(route, |(o, _)| o);
    obj.split('/').filter(|s| !s.is_empty()).take_while(|s| !s.starts_with('{')).collect::<Vec<_>>().join("/")
}

fn names(rule: Option<&Value>, who: &str) -> bool {
    let sub = format!("sub:{who}");
    rule.and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v.as_str() == Some(sub.as_str())))
}

impl State {
    fn may(&self, path: &str, who: &str, action: &str) -> bool {
        self.objects
            .get(path)
            .is_some_and(|(owner, doc)| owner == who || names(doc.get("$policy").and_then(|p| p.get(action)), who))
    }

    fn owns(&self, path: &str, who: &str) -> bool {
        self.objects.get(path).is_some_and(|(owner, _)| owner == who)
    }

    fn object(&mut self, req: &Req, who: &str, path: &str) -> Reply {
        let body: Map<String, Value> = serde_json::from_slice(&req.body).unwrap_or_default();
        match req.method.as_str() {
            "GET" if self.may(path, who, "read") => Reply::json(200, Value::Object(self.objects[path].1.clone())),
            "PUT" | "PATCH" => {
                if req.header("if-none-match").is_some() && self.objects.contains_key(path) {
                    return problem(412, "precondition-failed");
                }
                match self.objects.get_mut(path) {
                    None => {
                        self.objects.insert(path.to_string(), (who.to_string(), body));
                        Reply::empty(201)
                    }
                    Some((owner, doc)) if owner == who => {
                        doc.extend(body);
                        Reply::empty(200)
                    }
                    Some(_) => problem(403, "forbidden"),
                }
            }
            _ => problem(404, "not-found"),
        }
    }

    fn deploy(&mut self, req: &Req, who: &str, fault: Fault) -> Reply {
        let route = req.query("verb").unwrap_or_default();
        let anchor = anchor_of(&route);
        if !self.objects.contains_key(&anchor) {
            return problem(409, "object-binding");
        }
        if !self.owns(&anchor, who) {
            return problem(403, "forbidden");
        }
        match self.verbs.get_mut(&route) {
            None => {
                let mut policy = Map::new();
                policy.insert("owner".into(), json!(who));
                let code = req.body.clone();
                self.verbs.insert(route, Verb { policy, code, history: Vec::new(), code_by: who.to_string() });
                Reply::json(201, json!({}))
            }
            Some(v) => {
                v.history.push(std::mem::replace(&mut v.code, req.body.clone()));
                if fault != Fault::MarkerStaysFalse {
                    v.code_by = who.to_string();
                }
                Reply::json(200, json!({}))
            }
        }
    }

    fn property(&mut self, req: &Req, who: &str, route: &str, prop: &str, fault: Fault) -> Reply {
        let anchor = anchor_of(route);
        let (owns_anchor, writes_anchor) = (self.owns(&anchor, who), self.may(&anchor, who, "write"));
        if !self.may(&anchor, who, "read") {
            return problem(404, "not-found");
        }
        let Some(v) = self.verbs.get_mut(route) else { return problem(404, "not-found") };
        let owner = v.policy.get("owner").and_then(Value::as_str) == Some(who);
        let writer = owner || names(v.policy.get("write"), who);
        let missing = matches!((fault, prop), (Fault::NoRollback, "rollback") | (Fault::NoHistory, "history"));
        if missing {
            return problem(404, "not-found");
        }
        match (req.method.as_str(), prop) {
            ("OPTIONS", "rollback") if fault == Fault::RollbackOptionsBroken => problem(500, "internal"),
            ("OPTIONS", _) => {
                let allow = match prop {
                    "policy" => "GET, HEAD, PUT, PATCH, OPTIONS",
                    "code" if fault == Fault::NoCodePut => "GET, HEAD, DELETE, OPTIONS",
                    "code" => "GET, HEAD, PUT, DELETE, OPTIONS",
                    "history" => "GET, HEAD, OPTIONS",
                    _ => "POST, OPTIONS",
                };
                Reply::empty(204).with_header("allow", allow)
            }
            ("GET", "history") if writer => {
                let entries: Vec<Value> = v.history.iter().rev().map(|c| json!({"sha256": tag_of(c)})).collect();
                Reply::json(200, json!({"sha256": tag_of(&v.code), "history": entries}))
            }
            // Spaced JSON: the checks may not lean on how a server writes it.
            ("GET", "policy") => {
                Reply { body: serde_json::to_string_pretty(&v.policy).unwrap().into(), ..Reply::json(200, json!({})) }
            }
            ("PUT", "policy") => {
                let stores = owner || matches!(fault, Fault::PolicyWriteAccepted | Fault::RefusedPolicyStored);
                if stores {
                    let mut patch: Map<String, Value> = serde_json::from_slice(&req.body).unwrap_or_default();
                    patch.remove("owner");
                    v.policy.extend(patch);
                }
                if owner || fault == Fault::PolicyWriteAccepted {
                    Reply::json(200, Value::Object(v.policy.clone()))
                } else {
                    problem(403, "forbidden")
                }
            }
            ("GET", "code") => {
                let reply = Reply { content_type: "application/wasm", ..Reply::empty(200) };
                if fault == Fault::NoCodeTag {
                    return reply;
                }
                // Strong and opaque: nothing says an entity tag is the content's hash.
                reply.with_header("etag", &format!("\"rev-{}\"", v.history.len()))
            }
            ("PUT", "code") if owns_anchor && writer && fault != Fault::NoCodePut => {
                v.history.push(std::mem::replace(&mut v.code, req.body.clone()));
                if fault != Fault::MarkerStaysFalse {
                    v.code_by = who.to_string();
                }
                Reply::empty(204)
            }
            ("POST", "rollback") => {
                if !(writer && writes_anchor) || (fault == Fault::RollbackRefused && !owns_anchor) {
                    return problem(403, "forbidden");
                }
                let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let Some(code) = v.history.iter().find(|c| body["sha256"] == tag_of(c).as_str()).cloned() else {
                    return problem(404, "not-found");
                };
                if fault != Fault::RollbackRestoresNothing {
                    v.history.push(std::mem::replace(&mut v.code, code));
                }
                if fault != Fault::MarkerStaysTrue {
                    v.code_by = who.to_string();
                }
                if fault == Fault::RollbackChangesPolicy {
                    v.policy.insert("execute".into(), json!(["public"]));
                }
                if fault == Fault::RollbackChangesOwner {
                    v.policy.insert("owner".into(), json!(who));
                }
                Reply::empty(204)
            }
            ("DELETE", "code") if owner || fault == Fault::DeleteAccepted => {
                self.verbs.remove(route);
                Reply::empty(204)
            }
            _ => problem(403, "forbidden"),
        }
    }

    fn answer(&mut self, req: &Req, who: &str, features: &[&str], fault: Fault) -> Reply {
        if req.path() == "/.well-known/restact" {
            let listed: Vec<Value> = self
                .verbs
                .iter()
                .map(|(route, v)| {
                    let mine = v.policy.get("owner").and_then(Value::as_str) == Some(who) && v.code_by == who;
                    let name = route.rsplit(':').next().unwrap_or("");
                    json!({"route": route, "verb": {"name": name, "kind": "action"}, "ownedByCaller": mine})
                })
                .collect();
            return Reply::json(
                200,
                json!({"service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
                    "objectBinding": "strict", "features": features}, "verbs": listed}),
            );
        }
        let Some(path) = req.path().strip_prefix("/act/").map(stub::percent_decode) else {
            return problem(404, "not-found");
        };
        if (req.method.as_str(), path.as_str()) == ("POST", "modules") {
            return self.deploy(req, who, fault);
        }
        for prop in ["policy", "code", "history", "rollback"] {
            if let Some(route) = path.strip_suffix(&format!("/{prop}")).filter(|r| r.contains(':')) {
                return self.property(req, who, route, prop, fault);
            }
        }
        if !path.contains(':') {
            return self.object(req, who, &path);
        }
        if req.method == "POST" && self.verbs.contains_key(&path) {
            let input = String::from_utf8_lossy(&req.body);
            let echoed = input.strip_prefix("echo ").unwrap_or(&input).to_string();
            return Reply { content_type: "text/plain", body: echoed, ..Reply::empty(200) };
        }
        problem(404, "not-found")
    }
}

type Shared = Arc<Mutex<State>>;

fn server(features: &'static [&'static str], fault: Fault) -> (stub::Stub, Shared) {
    let state: Shared = Shared::default();
    let seen = state.clone();
    let srv = serve(move |req: &Req| {
        let who = match req.header("authorization") {
            Some("Bearer alice-tok") => "alice",
            Some("Bearer bob-tok") => "bob",
            _ => "anonymous",
        };
        let mut s = seen.lock().unwrap();
        let reply = s.answer(req, who, features, fault);
        s.log.push(format!("{who} {} {} -> {}", req.method, req.path(), reply.status));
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

/// Whether `who` sent `method` to a path ending in `tail` and was answered `status`.
fn happened(state: &Shared, who: &str, method: &str, tail: &str, status: u16) -> bool {
    let (head, end) = (format!("{who} {method} "), format!("{tail} -> {status}"));
    state.lock().unwrap().log.iter().any(|l| l.starts_with(&head) && l.ends_with(&end))
}

/// `id` fails against a server with `fault`, naming the sentence it rests on. `hit` is the request the fault
/// acts on, so a check that never sends it cannot pass this test.
#[track_caller]
fn assert_caught(id: &str, fault: Fault, sentence: &str, hit: (&str, &str, &str, u16)) {
    let (srv, state) = server(FEATURES, fault);
    let rep = run(&srv, id);
    assert_eq!(rep.tag(id), "FAIL", "{fault:?}: {id}: {}", rep.dump());
    assert!(rep.detail(id).contains(sentence), "{fault:?}: {id}: the note must quote '{sentence}': {}", rep.dump());
    let (who, method, tail, status) = hit;
    let log = state.lock().unwrap().log.join("\n");
    assert!(happened(&state, who, method, tail, status), "{fault:?}: the faulty request was never made:\n{log}");
}

#[test]
fn a_server_that_keeps_the_rules_passes_all_three() {
    let (srv, state) = server(FEATURES, Fault::None);
    let rep = run(&srv, &ALL.join(","));
    for id in ALL {
        assert_eq!(rep.tag(id), "PASS", "{id}: {}", rep.dump());
    }
    assert!(happened(&state, "bob", "POST", "/rollback", 204), "no rollback by the grantee");
    assert!(happened(&state, "bob", "PUT", "/policy", 403), "the grantee's policy write was never tried");
    assert!(happened(&state, "bob", "DELETE", "/code", 403), "the grantee's delete was never tried");
}

#[test]
fn without_verb_history_the_manage_check_says_the_control_did_not_run() {
    const NO_HISTORY: &[&str] = &["code-management", "object-binding", "object-policy"];
    let (srv, state) = server(NO_HISTORY, Fault::None);
    let rep = run(&srv, MANAGE);
    assert_eq!(rep.tag(MANAGE), "PASS", "{}", rep.dump());
    assert!(rep.detail(MANAGE).contains("control"), "the note must say the control did not run: {}", rep.dump());
    assert!(!happened(&state, "bob", "POST", "/rollback", 204), "no rollback without verb-history");
    assert!(happened(&state, "bob", "DELETE", "/code", 403), "the grantee's delete was never tried");
}

#[test]
fn a_server_without_object_policy_skips_all_three() {
    const NO_POLICY: &[&str] = &["code-management", "object-binding", "verb-history", "verb-owned-by-caller"];
    let (srv, _) = server(NO_POLICY, Fault::None);
    let rep = run(&srv, &ALL.join(","));
    for id in ALL {
        assert_eq!(rep.tag(id), "SKIP", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("object-policy"), "{id}: the skip must name the token: {}", rep.dump());
    }
}

#[test]
fn a_rollback_that_changes_the_policy_fails() {
    assert_caught(GRANTEE, Fault::RollbackChangesPolicy, Q_ROLLBACK_KEEPS, ("bob", "POST", "/rollback", 204));
}

#[test]
fn a_rollback_that_changes_the_owner_fails() {
    assert_caught(GRANTEE, Fault::RollbackChangesOwner, Q_ROLLBACK_KEEPS, ("bob", "POST", "/rollback", 204));
}

#[test]
fn a_refused_rollback_fails() {
    assert_caught(GRANTEE, Fault::RollbackRefused, Q_ROLLBACK_EXEMPT, ("bob", "POST", "/rollback", 403));
}

#[test]
fn a_refused_rollback_fails_the_manage_control() {
    assert_caught(MANAGE, Fault::RollbackRefused, Q_ROLLBACK_EXEMPT, ("bob", "POST", "/rollback", 403));
}

#[test]
fn a_marker_left_true_by_a_rollback_fails() {
    assert_caught(OWNED, Fault::MarkerStaysTrue, Q_ROLLBACK_WRITES, ("bob", "POST", "/rollback", 204));
}

#[test]
fn a_marker_left_false_by_the_owners_redeployment_fails() {
    let (srv, state) = server(FEATURES, Fault::MarkerStaysFalse);
    let rep = run(&srv, OWNED);
    assert_eq!(rep.tag(OWNED), "FAIL", "{}", rep.dump());
    assert!(rep.detail(OWNED).contains(Q_DEPLOY_SETS), "the note must quote '{Q_DEPLOY_SETS}': {}", rep.dump());
    // The fault acts on the owner's code write after the rollback, by either route.
    let log = state.lock().unwrap().log.clone();
    let rolled = log.iter().position(|l| l.starts_with("bob POST ") && l.ends_with("/rollback -> 204"));
    let redeployed = log[rolled.unwrap_or(log.len())..]
        .iter()
        .any(|l| l == "alice POST /act/modules -> 200" || (l.starts_with("alice PUT ") && l.ends_with("/code -> 204")));
    assert!(redeployed, "the owner never redeployed after the rollback:\n{}", log.join("\n"));
}

#[test]
fn a_grantee_policy_write_that_is_accepted_fails() {
    assert_caught(MANAGE, Fault::PolicyWriteAccepted, Q_MANAGE_POLICY, ("bob", "PUT", "/policy", 200));
}

#[test]
fn a_grantee_delete_that_is_accepted_fails() {
    assert_caught(MANAGE, Fault::DeleteAccepted, Q_MANAGE_DELETE, ("bob", "DELETE", "/code", 204));
    // The quoted words are the registry's, not the draft's.
    let (srv, _) = server(FEATURES, Fault::DeleteAccepted);
    let rep = run(&srv, MANAGE);
    assert!(rep.detail(MANAGE).contains("registry"), "the note must name its source: {}", rep.dump());
}

#[test]
fn a_refused_policy_write_that_is_stored_fails() {
    assert_caught(MANAGE, Fault::RefusedPolicyStored, Q_MANAGE_POLICY, ("bob", "PUT", "/policy", 403));
}

#[test]
fn the_rollback_target_does_not_come_from_the_code_tag() {
    for fault in [Fault::None, Fault::NoCodeTag] {
        let (srv, state) = server(FEATURES, fault);
        let rep = run(&srv, &ALL.join(","));
        for id in ALL {
            assert_eq!(rep.tag(id), "PASS", "{fault:?}: {id}: {}", rep.dump());
        }
        assert!(happened(&state, "alice", "GET", "/history", 200), "{fault:?}: the history was never read");
        assert!(happened(&state, "bob", "POST", "/rollback", 204), "{fault:?}: no rollback by the grantee");
    }
}

#[test]
fn a_server_without_a_property_the_rollback_needs_skips_or_drops_the_control() {
    // The fault, the property the notes must name, and the request that found it missing.
    for (fault, property, status) in
        [(Fault::NoRollback, "rollback", 404), (Fault::NoHistory, "history", 404), (Fault::NoCodePut, "code", 204)]
    {
        let (srv, state) = server(FEATURES, fault);
        let rep = run(&srv, &ALL.join(","));
        for id in [GRANTEE, OWNED] {
            assert_eq!(rep.tag(id), "SKIP", "{fault:?}: {id}: {}", rep.dump());
            assert!(rep.detail(id).contains(property), "{fault:?}: {id}: must name {property}: {}", rep.dump());
        }
        assert_eq!(rep.tag(MANAGE), "PASS", "{fault:?}: {}", rep.dump());
        let note = rep.detail(MANAGE);
        assert!(note.contains("control") && note.contains(property), "{fault:?}: {}", rep.dump());
        let asked = happened(&state, "alice", "OPTIONS", &format!("/{property}"), status);
        assert!(asked, "{fault:?}: the property's OPTIONS was never asked");
        assert!(!happened(&state, "bob", "POST", "/rollback", 204), "{fault:?}: no rollback was possible");
        assert!(happened(&state, "bob", "DELETE", "/code", 403), "{fault:?}: the grantee's delete was never tried");
    }
}

#[test]
fn a_property_question_answered_500_fails_all_three() {
    let (srv, _) = server(FEATURES, Fault::RollbackOptionsBroken);
    let rep = run(&srv, &ALL.join(","));
    for id in ALL {
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        assert!(rep.detail(id).contains("OPTIONS"), "{id}: must name the request: {}", rep.dump());
    }
}

#[test]
fn a_rollback_that_restores_nothing_fails() {
    for id in ALL {
        let (srv, state) = server(FEATURES, Fault::RollbackRestoresNothing);
        let rep = run(&srv, id);
        assert_eq!(rep.tag(id), "FAIL", "{id}: {}", rep.dump());
        let detail = rep.detail(id);
        assert!(
            detail.contains("rollback") && detail.contains(Q_ROLLBACK_RESTORES),
            "{id}: the note must name the rollback and quote '{Q_ROLLBACK_RESTORES}': {}",
            rep.dump()
        );
        assert!(happened(&state, "bob", "POST", "/rollback", 204), "{id}: the faulty rollback was never made");
    }
}
