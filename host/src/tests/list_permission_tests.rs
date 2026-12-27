//! Who finds an object, apart from who reads it (`$policy.list`). One table of stored situations; every
//! interface that shows or answers for an object is asked, for each kind of caller.
//!
//! Situations are planted through the store, so a case does not depend on what the write path accepts.
//! Before a caller is asked, `x` is made public and every read interface must answer, so a later "no"
//! is a decision about `x` and not a broken route. Writes are compared with the same request on a twin
//! object that has the same owner and writers and no `list`.
//!
//! The verb columns need the JS runner (`RESTACT_REQUIRE_JS=1` makes its absence a failure).

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::store::{Attrs, Store};
use crate::tests::grants_tests::{backends, token};
use crate::tests::read_resolver_tests::{principal, runner, tag_for, World};

const FEATURE: &str = "object-list-policy";
const UNPARSEABLE: &str = "{not json";
const PROBE: &str = r#"function invoke(i){
  var a = JSON.parse(i);
  if (a.op === "get")      { return "got:" + obj.getAt(a.p, "k"); }
  if (a.op === "query")    { return JSON.stringify(obj.query({prefix: a.p, limit: 50})); }
  if (a.op === "children") { return JSON.stringify(obj.shapeAt(a.p).children); }
  if (a.op === "shape")    { return JSON.stringify(obj.shapeAt(a.p).properties); }
  if (a.op === "set")      { obj.setAt(a.p, "k", "taken"); return "wrote"; }
  if (a.op === "del")      { obj.deleteAt(a.p); return "deleted"; }
  return "noop";
}"#;

/// `carol` owns `x`, `alice` the folders above it; the others are only ever named in rules.
const CALLERS: [&str; 7] = ["carol", "bob", "erin", "dave", "frank", "anonymous", "alice"];

/// What one caller gets for `x`: both, list only, read only, neither.
#[derive(Clone, Copy, PartialEq)]
enum Get {
    Both,
    ListOnly,
    ReadOnly,
    Neither,
}

impl Get {
    fn reads(self) -> bool {
        matches!(self, Get::Both | Get::ReadOnly)
    }
}

#[derive(Clone)]
struct Row {
    name: &'static str,
    f: Option<String>,
    g: Option<String>,
    x: Option<String>,
    owner: Option<&'static str>,
    inheritance_on: bool,
    /// One letter per caller of [`CALLERS`]: `B`oth, `L`ist only, `R`ead only, `-` neither.
    want: &'static str,
}

impl Row {
    fn want(&self, caller: usize) -> Get {
        match self.want.as_bytes()[caller] {
            b'B' => Get::Both,
            b'L' => Get::ListOnly,
            b'R' => Get::ReadOnly,
            b'-' => Get::Neither,
            c => panic!("{}: unknown letter {}", self.name, c as char),
        }
    }
    fn f(mut self, p: &str) -> Row {
        self.f = Some(p.to_string());
        self
    }
    fn g(mut self, p: &str) -> Row {
        self.g = Some(p.to_string());
        self
    }
    fn x(mut self, p: &str) -> Row {
        self.x = Some(p.to_string());
        self
    }
    fn owned_by(mut self, o: Option<&'static str>) -> Row {
        self.owner = o;
        self
    }
    /// Whether the rule of `f` decides for `x`, which has none of its own.
    fn governed_by_folder(&self) -> bool {
        self.inheritance_on && self.x.is_none()
    }
    /// `f` governs what is below it.
    fn governed(mut self) -> Row {
        self.inheritance_on = true;
        self
    }
}

fn row(name: &'static str, want: &'static str) -> Row {
    Row { name, f: None, g: None, x: None, owner: Some("carol"), inheritance_on: false, want }
}

/// A rule of `bob` and `dave` to read and `bob` and `erin` to list, with `more` members.
fn split(more: &str) -> String {
    format!(r#"{{"read":["sub:bob","sub:dave"],"list":["sub:bob","sub:erin"]{more}}}"#)
}

#[rustfmt::skip]
fn rows() -> Vec<Row> {
    // Columns: carol, bob, erin, dave, frank, anonymous, alice.
    vec![
        row("own list", "-BLR---").x(&split("")),
        row("own list leaves the owner out", "RBLR---")
            .x(r#"{"read":["owner","sub:bob","sub:dave"],"list":["sub:bob","sub:erin"]}"#),
        row("own list names the owner, read does not", "LBLR---")
            .x(r#"{"read":["sub:bob","sub:dave"],"list":["owner","sub:bob","sub:erin"]}"#),
        row("own list public", "LBLLLLL").x(r#"{"read":["sub:bob"],"list":["public"]}"#),
        row("own read public, list owner", "BRRRRRR").x(r#"{"read":["public"],"list":["owner"]}"#),
        row("own rule without list", "-B-B---").x(r#"{"read":["sub:bob","sub:dave"]}"#),
        row("own rule without list, owner and dave", "B--B---").x(r#"{"read":["owner","sub:dave"]}"#),
        row("own rule is not touched by a hand-down of list", "---B---")
            .f(r#"{"read":["sub:bob"],"list":["sub:erin"],"inherit":["list"]}"#)
            .x(r#"{"read":["sub:dave"]}"#),

        row("hand down list", "BLL----").f(&split(r#","inherit":["list"]"#)),
        row("hand down list, read says who lists", "BL-L---")
            .f(r#"{"read":["sub:bob","sub:dave"],"inherit":["list"]}"#),
        row("hand down list, read public", "BLLLLLL").f(r#"{"read":["public"],"inherit":["list"]}"#),
        row("hand down list, owner is the folder's", "B-L---L")
            .f(r#"{"read":["owner"],"list":["owner","sub:erin"],"inherit":["list"]}"#),

        row("hand down read and list", "BBLR---").f(&split(r#","inherit":["read","list"]"#)),
        row("hand down list and read", "BBLR---").f(&split(r#","inherit":["list","read"]"#)),
        row("hand down both without a list", "BB-B---")
            .f(r#"{"read":["sub:bob","sub:dave"],"inherit":["read","list"]}"#),
        row("hand down read only, folder list does not count", "BB-B---")
            .f(r#"{"read":["sub:bob","sub:dave"],"list":["sub:erin"],"inherit":["read"]}"#),

        // `inherited` stands for the readers from above, for listing too where the list follows `read`.
        row("hand down list, inherited takes in the readers above", "BLLL---")
            .f(r#"{"read":["sub:bob","sub:dave"],"inherit":["read"]}"#)
            .g(r#"{"read":["inherited","sub:erin"],"inherit":["list"]}"#),
        row("hand down both, inherited takes in the readers above", "BBBB---")
            .f(r#"{"read":["sub:bob","sub:dave"],"inherit":["read"]}"#)
            .g(r#"{"read":["inherited","sub:erin"],"inherit":["read","list"]}"#),
        row("inherited takes in no one a folder only lets list", "B-L----")
            .f(r#"{"read":["sub:bob"],"list":["sub:dave"],"inherit":["list"]}"#)
            .g(r#"{"read":["inherited","sub:erin"],"inherit":["list"]}"#),
        row("own inherited without a list", "-B-BB--")
            .f(&split(r#","inherit":["read","list"]"#))
            .x(r#"{"read":["inherited","sub:frank"]}"#),
        row("own inherited and a list, below a folder rule", "-BLRR--")
            .f(&split(r#","inherit":true"#))
            .x(r#"{"read":["inherited","sub:frank"],"list":["sub:bob","sub:erin"]}"#)
            .governed(),

        row("nearer rule without inherit closes both", "B------")
            .f(&split(r#","inherit":["read","list"]"#))
            .g(r#"{"read":["public"]}"#),
        row("nearer rule with a list and no inherit closes both", "B------")
            .f(&split(r#","inherit":["read","list"]"#))
            .g(r#"{"read":["sub:dave"],"list":["sub:erin"]}"#),

        row("folder rule with a list", "-BLR---").f(&split(r#","inherit":true"#)).governed(),
        row("folder rule, owner is the folder's", "-RL---B")
            .f(r#"{"inherit":true,"read":["owner","sub:bob"],"list":["owner","sub:erin"]}"#)
            .governed(),
        row("folder rule without list", "-B-B---")
            .f(r#"{"inherit":true,"read":["sub:bob","sub:dave"]}"#)
            .governed(),
        row("folder rule beats a nearer hand-down", "-BLR---")
            .f(&split(r#","inherit":true"#))
            .g(r#"{"read":["public"],"inherit":["list"]}"#)
            .governed(),

        row("no rule anywhere", "B------"),
        row("no rule, anonymous owns x", "BBBBBBB").owned_by(Some("anonymous")),
        row("no rule, x has no owner", "BBBBBBB").owned_by(None),
        row("hand down list, anonymous owns x", "RRBRRRR")
            .f(r#"{"read":["sub:bob"],"list":["sub:erin"],"inherit":["list"]}"#)
            .owned_by(Some("anonymous")),
    ]
}

struct Ans {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Ans {
    fn ok(&self) -> bool {
        self.status.is_success() || self.status == StatusCode::NOT_MODIFIED
    }

    fn code(&self) -> String {
        let v: Value = serde_json::from_str(&self.body).unwrap_or(Value::Null);
        v["restact_code"].as_str().unwrap_or("").to_string()
    }

    /// The answer with `path` taken out, and without what differs from one request to the next.
    fn without(&self, path: &str) -> (StatusCode, Vec<(String, String)>, String) {
        const VOLATILE: [&str; 4] = ["date", "content-length", "x-request-id", "traceparent"];
        let mut headers: Vec<(String, String)> = self
            .headers
            .iter()
            .filter(|(k, _)| !VOLATILE.contains(&k.as_str()))
            .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).replace(path, "X")))
            .collect();
        headers.sort();
        (self.status, headers, self.body.replace(path, "X"))
    }

    fn brief(&self) -> String {
        format!("{} {}", self.status.as_u16(), self.body.chars().take(160).collect::<String>())
    }
}

async fn req(w: &World, method: &str, uri: &str, who: &str, extra: &[(&str, &str)], body: &str) -> Ans {
    let mut b = Request::builder().method(method).uri(uri);
    if who != "anonymous" {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    }
    if !body.is_empty() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp = crate::grants::test_router(&w.st)
        .oneshot(b.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    // An open event stream has no end to read.
    if extra.iter().any(|(_, v)| *v == "text/event-stream") && status == StatusCode::OK {
        return Ans { status, headers, body: String::new() };
    }
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Ans { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
}

/// A world with this module's probe verb; `verbs` is false without the JS runner.
struct Rig {
    w: World,
    verb: String,
    verbs: bool,
}

impl Rig {
    async fn new(inner: std::sync::Arc<dyn Store>, tag: &str, inheritance_on: bool, runner: Option<&str>) -> Rig {
        let w = World::new(inner, tag, inheritance_on, None).await;
        let verb = format!("{}:lp", w.root());
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&w.st, r);
            w.deploy("alice", &verb, PROBE).await;
        }
        Rig { w, verb, verbs: runner.is_some() }
    }

    async fn verb(&self, who: &str, op: &str, p: &str) -> Ans {
        let body = json!({"op": op, "p": p}).to_string();
        req(&self.w, "POST", &format!("/act/{}", self.verb), who, &[], &body).await
    }

    /// Plants `f`, `f/g` and `f/g/x` under `root`; returns the path of `x`.
    fn arrange(&self, root: &str, r: &Row) -> String {
        self.w.plant(&format!("{root}/f"), Some("alice"), r.f.as_deref(), &[]);
        self.w.plant(&format!("{root}/f/g"), Some("alice"), r.g.as_deref(), &[]);
        let x = format!("{root}/f/g/x");
        let marker = format!("mark-{root}");
        self.w.plant(&x, r.owner, r.x.as_deref(), &[("k", marker.as_str())]);
        x
    }

    /// The same owner and writers as `x` of `r`, read by everyone or by nobody, with no `list`. An object with neither
    /// an owner nor a rule is written as a new one (ADR-0111), so its twin has neither. A folder that governs also says
    /// who sets the policy of `x` and who creates below it (ADR-0062), so the twin keeps it, without its `list`.
    fn twin(&self, r: &Row, reads: bool) -> String {
        let read = if reads { "public" } else { "sub:nobody" };
        let twin = if r.owner.is_none() {
            row("twin", "-------")
        } else if r.governed_by_folder() {
            row("twin", "-------").f(&format!(r#"{{"inherit":true,"read":["{read}"]}}"#))
        } else {
            let own = row("twin", "-------").x(&format!(r#"{{"read":["{read}"]}}"#));
            match r.f.as_deref().filter(|_| r.inheritance_on) {
                Some(folder) => {
                    let mut rule: Value = serde_json::from_str(folder).expect("folder rule");
                    rule.as_object_mut().expect("folder rule").remove("list");
                    own.f(&rule.to_string())
                }
                None => own,
            }
        };
        self.arrange(&self.w.root(), &twin.owned_by(r.owner))
    }

    fn attrs(&self, path: &str) -> Attrs {
        self.w.store.get_attrs(path).expect("attrs")
    }

    fn restore(&self, path: &str, attrs: &Attrs) {
        self.w.store.put_attrs(path, attrs).expect("restore");
    }

    /// The listing under `root`, and the entry of `path` in it.
    async fn listing(&self, who: &str, root: &str, path: &str, query: &str) -> (Ans, Option<Value>) {
        let a = req(&self.w, "GET", &format!("/act?prefix={root}/&pageSize=100{query}"), who, &[], "").await;
        let entry = serde_json::from_str::<Value>(&a.body)
            .ok()
            .and_then(|v| v["objects"].as_array().and_then(|o| o.iter().find(|o| o["path"] == path).cloned()));
        (a, entry)
    }
}

type Headers = &'static [(&'static str, &'static str)];

/// The requests that name one path: name, method, query and headers.
const FACES: [(&str, &str, &str, Headers); 8] = [
    ("GET", "GET", "", &[]),
    ("HEAD", "HEAD", "", &[]),
    ("GET If-None-Match", "GET", "", &[("if-none-match", "*")]),
    ("?meta=access", "GET", "?meta=access", &[]),
    ("?meta=provenance", "GET", "?meta=provenance", &[]),
    ("SSE subscribe", "GET", "", &[("accept", "text/event-stream")]),
    ("?meta=policy", "GET", "?meta=policy", &[]),
    ("?meta=policy&raw=1", "GET", "?meta=policy&raw=1", &[]),
];

async fn face(w: &World, f: usize, who: &str, path: &str) -> Ans {
    let (_, method, query, headers) = FACES[f];
    req(w, method, &format!("/act/{path}{query}"), who, headers, "").await
}

/// Whether a `shape` answer names the member of `x`.
fn names_k(a: &Ans) -> bool {
    a.status == StatusCode::OK && a.body.contains('k')
}

/// Every place that shows or answers for `x` without writing it.
async fn check_reads(rig: &Rig, r: &Row, caller: usize, at: &str, wrong: &mut Vec<String>) {
    let who = CALLERS[caller];
    let want = r.want(caller);
    let root = rig.w.root();
    let x = rig.arrange(&root, r);
    let parent = format!("{root}/f/g");
    // As long as the path of `x`, and holding nothing.
    let absent = format!("{root}/f/g/o");
    let marker = format!("mark-{root}");
    let at = format!("{at} / {who}");

    let stored = rig.attrs(&x);
    let mut open = stored.clone();
    open.insert("$policy".to_string(), Value::from(r#"{"read":["public"]}"#));
    rig.restore(&x, &open);
    for (f, (name, ..)) in FACES.iter().enumerate().take(6) {
        let a = face(&rig.w, f, who, &x).await;
        assert!(a.ok(), "{at} / {name}: control failed on a public x: {}", a.brief());
    }
    for q in ["", "&readMask=k", &format!("&filter=k={marker}")] {
        let (a, entry) = rig.listing(who, &root, &x, q).await;
        assert!(entry.is_some(), "{at} / GET /act{q}: control failed on a public x: {}", a.brief());
    }
    if rig.verbs {
        let (get, query) = (rig.verb(who, "get", &x).await, rig.verb(who, "query", &format!("{root}/")).await);
        let (children, shape) = (rig.verb(who, "children", &parent).await, rig.verb(who, "shape", &x).await);
        assert!(get.body.contains(&marker), "{at} / get-at: control failed: {}", get.brief());
        assert!(query.body.contains(&x), "{at} / object.query: control failed: {}", query.brief());
        assert!(children.body.contains(&x), "{at} / children: control failed: {}", children.brief());
        assert!(names_k(&shape), "{at} / shape-at: control failed: {}", shape.brief());
    }
    rig.restore(&x, &stored);

    // Faces 0 to 5 answer a reader, and only 0, 1, 2 and 3 tell a list-only caller from a stranger.
    for (f, &(name, ..)) in FACES.iter().enumerate().take(6) {
        let a = face(&rig.w, f, who, &x).await;
        let listed_refusal =
            want == Get::ListOnly && matches!(name, "GET" | "HEAD" | "GET If-None-Match" | "?meta=access");
        if want.reads() {
            if !a.ok() {
                wrong.push(format!("{at} / {name}: expected an answer, got {}", a.brief()));
            }
        } else if listed_refusal {
            let shows = a.headers.contains_key(header::ETAG)
                || a.body.contains(&marker)
                || r.owner.is_some_and(|o| a.body.contains(o));
            if a.status != StatusCode::FORBIDDEN || (name != "HEAD" && a.code() != "forbidden") || shows {
                wrong.push(format!(
                    "{at} / {name}: expected 403 forbidden without tag, value or owner, got {} {:?}",
                    a.brief(),
                    a.headers.get(header::ETAG)
                ));
            }
        } else {
            let reference = face(&rig.w, f, who, &absent).await;
            if a.without(&x) != reference.without(&absent) {
                wrong.push(format!(
                    "{at} / {name}: expected the answer of an absent path {}, got {}",
                    reference.brief(),
                    a.brief()
                ));
            }
        }
    }

    // The policy channel is decided by who may set the policy, as for an object without a list.
    let twin = rig.twin(r, want.reads());
    for (f, (name, ..)) in FACES.iter().enumerate().skip(6) {
        let (a, reference) = (face(&rig.w, f, who, &x).await, face(&rig.w, f, who, &twin).await);
        if a.status != reference.status {
            wrong.push(format!("{at} / {name}: expected {}, got {}", reference.status.as_u16(), a.brief()));
        }
    }

    let gate = crate::registrations::event_read_gate(
        &*rig.w.st.exec,
        &rig.w.st.event_bus.publish(&x, "note", "{}"),
        &principal(who),
    );
    if gate.is_ok() != want.reads() {
        wrong.push(format!("{at} / SSE event gate: expected admitted={}, got {gate:?}", want.reads()));
    }

    let full = json!({"path": x, "properties": 1});
    let short = json!({"path": x});
    let mut masked = full.clone();
    masked["values"] = json!({"k": marker});
    let filter = format!("&filter=k={marker}");
    let listings = [
        ("GET /act", "", Some(&full), Some(&short)),
        ("GET /act readMask", "&readMask=k", Some(&masked), Some(&short)),
        ("GET /act filter", filter.as_str(), Some(&full), None),
    ];
    for (name, q, both, list_only) in listings {
        let expected = match want {
            Get::Both => both,
            Get::ListOnly => list_only,
            Get::ReadOnly | Get::Neither => None,
        };
        let (a, entry) = rig.listing(who, &root, &x, q).await;
        if a.status != StatusCode::OK || entry.as_ref() != expected {
            wrong.push(format!("{at} / {name}: expected {expected:?}, got {} {entry:?}", a.status.as_u16()));
        }
    }

    if !rig.verbs {
        return;
    }
    let get = rig.verb(who, "get", &x).await;
    if want.reads() {
        if !get.body.contains(&marker) {
            wrong.push(format!("{at} / get-at: expected the value, got {}", get.brief()));
        }
    } else {
        let reference = rig.verb(who, "get", &absent).await;
        if get.without(&x) != reference.without(&absent) {
            wrong.push(format!("{at} / get-at: expected the answer of an absent path, got {}", get.brief()));
        }
    }
    let shape = rig.verb(who, "shape", &x).await;
    if want.reads() {
        if !names_k(&shape) {
            wrong.push(format!("{at} / shape-at: expected the member, got {}", shape.brief()));
        }
    } else {
        let reference = rig.verb(who, "shape", &absent).await;
        if shape.without(&x) != reference.without(&absent) {
            wrong.push(format!("{at} / shape-at: expected the answer of an absent path, got {}", shape.brief()));
        }
    }
    let shown = want == Get::Both;
    for (name, op, p) in [("object.query", "query", format!("{root}/")), ("children of shape", "children", parent)] {
        let a = rig.verb(who, op, &p).await;
        if a.status != StatusCode::OK || a.body.contains(&x) != shown {
            wrong.push(format!("{at} / {name}: expected present={shown}, got {}", a.brief()));
        }
    }
}

/// Every write answers as on the twin, which has no `list`.
async fn check_writes(rig: &Rig, r: &Row, caller: usize, at: &str, wrong: &mut Vec<String>) {
    let who = CALLERS[caller];
    let root = rig.w.root();
    let x = rig.arrange(&root, r);
    let twin = rig.twin(r, r.want(caller).reads());
    let at = format!("{at} / {who}");

    // A signed-in caller who owns neither x nor the folders is refused on a public x, so a write reaches it.
    if r.owner == Some("carol") && !["carol", "alice", "anonymous"].contains(&who) {
        let stored = rig.attrs(&x);
        let mut open = stored.clone();
        open.insert("$policy".to_string(), Value::from(r#"{"read":["public"]}"#));
        rig.restore(&x, &open);
        for method in ["PUT", "DELETE"] {
            let body = if method == "PUT" { r#"{"k":"changed"}"# } else { "" };
            let a = req(&rig.w, method, &format!("/act/{x}"), who, &[], body).await;
            assert_eq!(a.status, StatusCode::FORBIDDEN, "{at} / {method}: control failed: {}", a.brief());
        }
        rig.restore(&x, &stored);
    }

    let body = r#"{"k":"changed"}"#;
    let writes: [(&str, &str, Headers, &str); 6] = [
        ("PUT", "PUT", &[], body),
        ("PUT If-Match", "PUT", &[("if-match", "\"no-such-tag\"")], body),
        ("PUT If-None-Match", "PUT", &[("if-none-match", "*")], body),
        ("PATCH", "PATCH", &[], body),
        ("DELETE", "DELETE", &[], ""),
        ("DELETE If-Match", "DELETE", &[("if-match", "\"no-such-tag\"")], ""),
    ];
    let (stored, twin_stored) = (rig.attrs(&x), rig.attrs(&twin));
    for (name, method, headers, body) in writes {
        let a = req(&rig.w, method, &format!("/act/{x}"), who, headers, body).await;
        let b = req(&rig.w, method, &format!("/act/{twin}"), who, headers, body).await;
        let seen = |a: &Ans, p: &str| (a.status, a.body.replace(p, "X"), a.headers.contains_key(header::ETAG));
        if seen(&a, &x) != seen(&b, &twin) {
            wrong.push(format!("{at} / {name}: expected {}, got {}", b.brief(), a.brief()));
        }
        rig.restore(&x, &stored);
        rig.restore(&twin, &twin_stored);
    }
    if !rig.verbs {
        return;
    }
    for op in ["set", "del"] {
        let (a, b) = (rig.verb(who, op, &x).await, rig.verb(who, op, &twin).await);
        if (a.status, a.body.replace(&x, "X")) != (b.status, b.body.replace(&twin, "X")) {
            wrong.push(format!("{at} / {op}-at: expected {}, got {}", b.brief(), a.brief()));
        }
        rig.restore(&x, &stored);
        rig.restore(&twin, &twin_stored);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_interface_shows_what_the_read_and_list_rules_give() {
    let runner = runner();
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("lp");
        let _scratch = b.scratch(&tag);
        let plain = Rig::new(b.store.clone(), &tag, false, runner.as_deref()).await;
        let governing = Rig::new(b.store.clone(), &tag, true, runner.as_deref()).await;
        for r in rows() {
            let rig = if r.inheritance_on { &governing } else { &plain };
            let at = format!("[{}] {}", b.name, r.name);
            for caller in 0..CALLERS.len() {
                check_reads(rig, &r, caller, &at, &mut wrong).await;
                check_writes(rig, &r, caller, &at, &mut wrong).await;
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong cells:\n{}", wrong.len(), wrong.join("\n"));
}

/// The refusal of a list-only caller says nothing about the object.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_403_of_a_list_only_caller_is_the_same_for_any_object() {
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("lf");
        let _scratch = b.scratch(&tag);
        let w = World::new(b.store.clone(), &tag, false, None).await;
        let root = w.root();
        let rule = r#"{"read":["owner"],"list":["owner","sub:erin"]}"#;
        let (a, c) = (format!("{root}/a"), format!("{root}/c"));
        let long = "z".repeat(4000);
        w.plant(&a, Some("carol"), Some(rule), &[("salary", "mark-a")]);
        w.plant(&c, Some("dave"), Some(rule), &[("diagnosis", "mark-c"), ("note", long.as_str())]);
        let range: &[(&str, &str)] = &[("range", "bytes=0-1")];
        for (method, query, extra) in
            [("GET", "", &[][..]), ("HEAD", "", &[][..]), ("GET", "?meta=access", &[][..]), ("GET", "", range)]
        {
            let at = format!("[{}] {method} {query} {extra:?}", b.name);
            let one = req(&w, method, &format!("/act/{a}{query}"), "erin", extra, "").await;
            let other = req(&w, method, &format!("/act/{c}{query}"), "erin", extra, "").await;
            if one.status != StatusCode::FORBIDDEN || (method == "GET" && one.code() != "forbidden") {
                wrong.push(format!("{at}: expected 403 forbidden, got {}", one.brief()));
            }
            if one.headers.contains_key(header::ETAG) {
                wrong.push(format!("{at}: the refusal carries an entity tag"));
            }
            for hidden in ["salary", "mark-a", "carol"] {
                if one.body.contains(hidden) {
                    wrong.push(format!("{at}: the refusal names {hidden}: {}", one.body));
                }
            }
            if one.without(&a) != other.without(&c) {
                wrong.push(format!("{at}: two objects are refused differently: {} / {}", one.brief(), other.brief()));
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong answers:\n{}", wrong.len(), wrong.join("\n"));
}

/// Pages of one hold every object the caller finds, once; a filter on a value leaves out what the caller may not read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paged_listing_holds_each_object_once_and_a_filter_only_the_readable_ones() {
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("lg");
        let _scratch = b.scratch(&tag);
        let w = World::new(b.store.clone(), &tag, false, None).await;
        let root = w.root();
        let (shut, open) = (r#"{"read":["owner"],"list":["sub:erin"]}"#, r#"{"read":["sub:erin"]}"#);
        let unlisted = r#"{"read":["sub:erin"],"list":["owner"]}"#;
        for (name, rule) in [("a", shut), ("b", open), ("c", unlisted), ("d", shut), ("e", open)] {
            w.plant(&format!("{root}/{name}"), Some("carol"), Some(rule), &[("k", "v")]);
        }
        for (query, want) in [("", vec!["a", "b", "d", "e"]), ("&filter=k=v", vec!["b", "e"])] {
            let at = format!("[{}] {query}", b.name);
            let (mut found, mut next) = (Vec::new(), String::new());
            for _ in 0..12 {
                let uri = format!("/act?prefix={root}/&pageSize=1{query}{next}");
                let page = req(&w, "GET", &uri, "erin", &[], "").await;
                assert_eq!(page.status, StatusCode::OK, "{at}: {}", page.brief());
                let v: Value = serde_json::from_str(&page.body).expect("page");
                found.extend(v["objects"].as_array().expect("objects").iter().map(|o| o["path"].clone()));
                next = match v["nextPageToken"].as_str() {
                    Some(t) => format!("&pageToken={t}"),
                    None => break,
                };
            }
            let want: Vec<Value> = want.iter().map(|n| Value::from(format!("{root}/{n}"))).collect();
            if found != want {
                wrong.push(format!("{at}: expected {want:?}, got {found:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong listings:\n{}", wrong.len(), wrong.join("\n"));
}

/// A caller on both lists who may read no member finds the object with a count of zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_on_both_lists_who_reads_no_member_finds_the_object_with_a_count_of_zero() {
    let runner = runner();
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("lz");
        let _scratch = b.scratch(&tag);
        let w = World::new(b.store.clone(), &tag, false, None).await;
        let root = w.root();
        let rule = r#"{"read":["sub:bob"],"list":["sub:bob"]}"#;
        let mut cases = Vec::new();
        let empty = format!("{root}/empty");
        w.plant(&empty, Some("carol"), Some(rule), &[]);
        cases.push(("no members", empty));
        if let Some(r) = runner.as_deref() {
            crate::bootstrap::bootstrap_js_runner(&w.st, r);
            let route = format!("{root}/{{id}}:decl");
            w.deploy("carol", &route, "function invoke(i){ return i; }").await;
            let decl = r#"{"dataProperties":[{"name":"k","acl":{"read":["owner"],"write":["owner"]}}]}"#;
            let a = req(&w, "PUT", &format!("/act/{root}/%7Bid%7D:decl/props"), "carol", &[], decl).await;
            assert_eq!(a.status, StatusCode::NO_CONTENT, "[{}] declare: {}", b.name, a.brief());
            let closed = format!("{root}/closed");
            w.plant(&closed, Some("carol"), Some(rule), &[("k", "v")]);
            cases.push(("every member closed", closed));
        }
        // Without a list the answer does not change: no readable member and not the owner is no entry.
        let plain = format!("{root}/plain");
        w.plant(&plain, Some("carol"), Some(r#"{"read":["sub:bob"]}"#), &[]);
        let listed = req(&w, "GET", &format!("/act?prefix={root}/"), "bob", &[], "").await;
        assert_eq!(listed.status, StatusCode::OK, "[{}] {}", b.name, listed.brief());
        let v: Value = serde_json::from_str(&listed.body).expect("listing");
        let entry = |p: &str| v["objects"].as_array().and_then(|o| o.iter().find(|o| o["path"] == p).cloned());
        if let Some(e) = entry(&plain) {
            wrong.push(format!("[{}] without a list: expected no entry, got {e}", b.name));
        }
        for (name, path) in cases {
            let want = json!({"path": path, "properties": 0});
            if entry(&path).as_ref() != Some(&want) {
                wrong.push(format!("[{}] {name}: expected {want}, got {:?}", b.name, entry(&path)));
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong answers:\n{}", wrong.len(), wrong.join("\n"));
}

/// Where the lists cannot be resolved, nobody gets a 403 or an entry, and the answer is the one of an object
/// whose own policy cannot be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rule_that_cannot_be_read_never_becomes_a_403_or_an_entry() {
    let folder = r#"{"read":["public"],"list":["public"],"inherit":["list"]}"#;
    // (name, the unreadable folder rule or `None` for a store fault, the path below the root that faults)
    let cases = [
        ("store fault on the folder between", None, "f/g"),
        ("store fault on the deciding folder", None, "f"),
        ("unparseable rule between", Some(UNPARSEABLE), "f/g"),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("lx");
        let _scratch = b.scratch(&tag);
        let w = World::new(b.store.clone(), &tag, false, None).await;
        for (name, broken, faulted) in cases {
            for who in ["erin", "anonymous"] {
                let at = format!("[{}] {name} / {who}", b.name);
                let root = w.root();
                w.plant(&format!("{root}/f"), Some("alice"), Some(folder), &[]);
                w.plant(&format!("{root}/f/g"), Some("alice"), broken, &[]);
                let x = format!("{root}/f/g/x");
                w.plant(&x, Some("carol"), None, &[("k", "v")]);
                let own = format!("{root}/own");
                w.plant(&own, Some("carol"), broken, &[("k", "v")]);
                for (method, query) in [("GET", ""), ("HEAD", ""), ("GET", "?meta=access")] {
                    if broken.is_none() {
                        w.store.fail_get_attrs(&own);
                    }
                    let reference = req(&w, method, &format!("/act/{own}{query}"), who, &[], "").await;
                    w.store.heal();
                    let injected = w.store.injected();
                    if broken.is_none() {
                        w.store.fail_get_attrs(&format!("{root}/{faulted}"));
                    }
                    let a = req(&w, method, &format!("/act/{x}{query}"), who, &[], "").await;
                    if broken.is_none() && w.store.injected() == injected {
                        wrong.push(format!("{at} / {method} {query}: the fault did not fire"));
                    }
                    w.store.heal();
                    if a.status != reference.status || a.status == StatusCode::FORBIDDEN {
                        wrong.push(format!(
                            "{at} / {method} {query}: expected {}, got {}",
                            reference.status.as_u16(),
                            a.brief()
                        ));
                    }
                }
                let injected = w.store.injected();
                if broken.is_none() {
                    w.store.fail_get_attrs(&format!("{root}/{faulted}"));
                }
                let a = req(&w, "GET", &format!("/act?prefix={root}/"), who, &[], "").await;
                if broken.is_none() && w.store.injected() == injected {
                    wrong.push(format!("{at} / GET /act: the fault did not fire"));
                }
                w.store.heal();
                if a.body.contains(&x) {
                    wrong.push(format!("{at} / GET /act: expected no entry, got {}", a.brief()));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong answers:\n{}", wrong.len(), wrong.join("\n"));
}

/// `?meta=policy` shows the list that applies, and the folder only when a folder handed it down.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn meta_policy_shows_the_list_and_the_folder_it_comes_from() {
    let both = r#"{"read":["owner","sub:bob"],"list":["sub:erin"],"inherit":["read","list"]}"#;
    let listed = json!(["sub:erin"]);
    // (row, the `list` shown, the folder named in `listFrom`)
    let cases: Vec<(Row, Option<Value>, Option<&str>)> = vec![
        (row("own list", "-------").x(r#"{"read":["owner"],"list":["sub:erin"]}"#), Some(listed.clone()), None),
        (row("own rule without list", "-------").x(r#"{"read":["owner"]}"#), None, None),
        (row("no rule", "-------"), None, None),
        (
            row("handed down list", "-------").f(r#"{"read":["owner"],"list":["sub:erin"],"inherit":["list"]}"#),
            Some(listed.clone()),
            Some("f"),
        ),
        (
            row("handed down list, the folder has none", "-------").f(r#"{"read":["sub:erin"],"inherit":["list"]}"#),
            Some(listed.clone()),
            Some("f"),
        ),
        (row("handed down both", "-------").f(both), Some(listed.clone()), Some("f")),
        (
            row("handed down read only", "-------").f(r#"{"read":["owner"],"list":["sub:erin"],"inherit":["read"]}"#),
            None,
            None,
        ),
        (
            row("a folder rule governs", "-------")
                .f(r#"{"inherit":true,"read":["public"],"list":["sub:erin"]}"#)
                .governed(),
            Some(listed.clone()),
            None,
        ),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("lm");
        let _scratch = b.scratch(&tag);
        let plain = Rig::new(b.store.clone(), &tag, false, None).await;
        let governing = Rig::new(b.store.clone(), &tag, true, None).await;
        for (r, list, folder) in &cases {
            let rig = if r.inheritance_on { &governing } else { &plain };
            let root = rig.w.root();
            let x = rig.arrange(&root, r);
            let at = format!("[{}] {}", b.name, r.name);
            let manager = if r.inheritance_on { "alice" } else { "carol" };
            let uri = format!("/act/{x}?meta=policy");
            let a = req(&rig.w, "GET", &uri, manager, &[], "").await;
            if a.status != StatusCode::OK {
                wrong.push(format!("{at}: {manager} reading the policy answered {}", a.brief()));
                continue;
            }
            let v: Value = serde_json::from_str(&a.body).expect("policy JSON");
            if v.get("list") != list.as_ref() {
                wrong.push(format!("{at}: list is {:?}, expected {list:?}", v.get("list")));
            }
            let from = folder.map(|f| json!(format!("{root}/{f}")));
            if v.get("listFrom") != from.as_ref() {
                wrong.push(format!("{at}: listFrom is {:?}, expected {from:?}", v.get("listFrom")));
            }
            if r.x.is_some() {
                let raw = req(&rig.w, "GET", &format!("{uri}&raw=1"), manager, &[], "").await;
                let v: Value = serde_json::from_str(&raw.body).unwrap_or(Value::Null);
                if v.get("list") != list.as_ref() {
                    wrong.push(format!("{at}: the stored list reads back as {}", raw.brief()));
                }
            }
            for who in ["bob", "erin", "anonymous"] {
                let a = req(&rig.w, "GET", &uri, who, &[], "").await;
                if a.status != StatusCode::NOT_FOUND || a.body.contains("sub:erin") || a.body.contains("listFrom") {
                    wrong.push(format!("{at}: {who} may not set the policy, got {}", a.brief()));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong answers:\n{}", wrong.len(), wrong.join("\n"));
}

#[tokio::test]
async fn the_host_advertises_object_list_policy() {
    for b in backends() {
        let tag = tag_for("lt");
        let w = World::new(b.store.clone(), &tag, false, None).await;
        let doc = crate::discovery::service_config_json(&w.st);
        let features = doc["features"].as_array().expect("features");
        for wanted in [FEATURE, "object-policy", "object-listing"] {
            assert!(features.iter().any(|f| f == wanted), "[{}] {wanted} is missing: {features:?}", b.name);
        }
    }
}

/// A `list` or `inherit` array the host cannot apply is refused and stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_or_inherit_array_that_cannot_apply_is_refused() {
    let many: Vec<String> = (0..65).map(|i| format!("sub:u{i}")).collect();
    let most: Vec<String> = many[..64].to_vec();
    // (name, policy, what the detail must hold)
    let cases: Vec<(&str, Value, &[&str])> = vec![
        ("inherited in list", json!({"read": ["owner"], "list": ["inherited"]}), &["list", "inherited"]),
        ("readers in list", json!({"read": ["owner"], "list": ["readers:ws/a"]}), &["list", "readers"]),
        ("empty list", json!({"read": ["owner"], "list": []}), &["list"]),
        ("65 entries", json!({"read": ["owner"], "list": many}), &["list", "64"]),
        ("repeated read", json!({"read": ["owner"], "inherit": ["read", "read"]}), &["inherit"]),
        ("repeated list", json!({"read": ["owner"], "inherit": ["list", "list"]}), &["inherit"]),
        ("unknown word", json!({"read": ["owner"], "inherit": ["write"]}), &["inherit", "list"]),
        ("a known and an unknown word", json!({"read": ["owner"], "inherit": ["read", "all"]}), &["inherit", "list"]),
    ];
    // What a host that does not know the member or the arrays says, which would pass for the wrong reason.
    let unrelated = ["unknown member", "expected a boolean"];
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("ln");
        let _scratch = b.scratch(&tag);
        let w = World::new(b.store.clone(), &tag, false, None).await;
        let root = w.root();

        // The accepted forms, so a refusal below is about what is wrong and not about the member.
        for (i, policy) in [
            json!({"read": ["owner"], "list": ["public"]}),
            json!({"read": ["owner"], "list": most}),
            json!({"read": ["owner"], "inherit": ["list"]}),
            json!({"read": ["owner"], "inherit": ["list", "read"]}),
        ]
        .into_iter()
        .enumerate()
        {
            let body = json!({"$policy": policy}).to_string();
            let a = req(&w, "PUT", &format!("/act/{root}/ok{i}"), "carol", &[], &body).await;
            if a.status != StatusCode::CREATED {
                wrong.push(format!("[{}] accepted form {i}: {}", b.name, a.brief()));
            }
        }

        let kept = format!("{root}/kept");
        w.plant(&kept, Some("carol"), Some(r#"{"read":["owner"]}"#), &[("k", "v")]);
        let before = w.store.get_attrs(&kept).expect("kept");
        for (i, (name, policy, says)) in cases.iter().enumerate() {
            let body = json!({"$policy": policy}).to_string();
            let new = format!("{root}/new{i}");
            for path in [&new, &kept] {
                let a = req(&w, "PUT", &format!("/act/{path}"), "carol", &[], &body).await;
                let v: Value = serde_json::from_str(&a.body).unwrap_or(Value::Null);
                let detail = v["detail"].as_str().unwrap_or("");
                if a.status != StatusCode::BAD_REQUEST
                    || a.code() != "invalid-input"
                    || says.iter().any(|s| !detail.contains(s))
                    || unrelated.iter().any(|s| detail.contains(s))
                {
                    wrong.push(format!("[{}] {name}: expected 400 naming {says:?}, got {}", b.name, a.brief()));
                }
            }
            if !w.store.get_attrs(&new).expect("new").is_empty() {
                wrong.push(format!("[{}] {name}: a refused creation stored an object", b.name));
            }
            if w.store.get_attrs(&kept).expect("kept") != before {
                wrong.push(format!("[{}] {name}: a refused write changed the object", b.name));
                w.store.put_attrs(&kept, &before).expect("restore");
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong answers:\n{}", wrong.len(), wrong.join("\n"));
}

/// Verbs have no `list`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_verb_policy_with_list_is_refused() {
    let Some(runner) = runner() else { return };
    for b in backends() {
        let n = b.name;
        let tag = tag_for("lv");
        let _scratch = b.scratch(&tag);
        let w = World::new(b.store.clone(), &tag, false, None).await;
        crate::bootstrap::bootstrap_js_runner(&w.st, &runner);
        let root = w.root();
        // The clean-up counts objects, and a verb is none.
        w.plant(&root, Some("carol"), None, &[]);
        let route = format!("{root}:go");
        w.deploy("carol", &route, PROBE).await;
        let uri = format!("/act/{route}/policy");

        let ok = req(&w, "PUT", &uri, "carol", &[], r#"{"read":["owner"]}"#).await;
        assert!(ok.status.is_success(), "[{n}] control: a verb policy is written: {}", ok.brief());
        let before = req(&w, "GET", &uri, "carol", &[], "").await;
        let a = req(&w, "PUT", &uri, "carol", &[], r#"{"read":["owner"],"list":["public"]}"#).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "[{n}] {}", a.brief());
        assert_eq!(a.code(), "invalid-input", "[{n}] {}", a.brief());
        assert!(a.body.contains("list"), "[{n}] the refusal names the member: {}", a.body);
        let after = req(&w, "GET", &uri, "carol", &[], "").await;
        assert_eq!(after.body, before.body, "[{n}] nothing is stored");
    }
}

type Frames = axum::body::BodyDataStream;

/// The open stream of `topic`, with everything below it when `subtree`.
async fn stream(w: &World, who: &str, topic: &str, subtree: bool) -> Frames {
    let scope = if subtree { "?scope=subtree" } else { "" };
    let mut b = Request::builder().uri(format!("/act/{topic}{scope}")).header(header::ACCEPT, "text/event-stream");
    if who != "anonymous" {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    }
    let resp =
        crate::grants::test_router(&w.st).oneshot(b.body(Body::empty()).expect("request")).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK, "{who} opens the stream of {topic}");
    resp.into_body().into_data_stream()
}

/// What `frames` holds once every one of `wanted` came and then nothing more.
async fn drain(frames: &mut Frames, wanted: &[&str]) -> String {
    use tokio_stream::StreamExt;
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut text = String::new();
    loop {
        // The object's own events and those from below it are merged, so the last one published may not come last.
        let quiet = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
        let until = if wanted.iter().all(|w| text.contains(w)) { quiet.min(end) } else { end };
        match tokio::time::timeout_at(until, frames.next()).await {
            Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            _ => return text,
        }
    }
}

struct Open {
    who: &'static str,
    folder: bool,
    /// Whether the events of the object belong in it.
    shown: bool,
    frames: Frames,
}

/// Reads every open stream until `last`, which only a folder's stream carries, and compares what it holds of `x`.
async fn check_frames(
    open: &mut [Open],
    x: &str,
    event: &str,
    sent: bool,
    last: &str,
    at: &str,
    wrong: &mut Vec<String>,
) {
    let frame = format!("event: {event}");
    let read = open.iter_mut().map(|o| async {
        let shown = o.shown && sent;
        let mut wanted = Vec::new();
        if o.folder {
            wanted.push(last);
        }
        if shown {
            wanted.push(frame.as_str());
        }
        (o.who, o.folder, shown, drain(&mut o.frames, &wanted).await)
    });
    for (who, folder, shown, text) in futures_util::future::join_all(read).await {
        let name = if folder { "folder stream" } else { "own stream" };
        if folder && !text.contains(last) {
            wrong.push(format!("{at} / {who} / {name}: the stream is not live: {text:?}"));
        }
        if (text.contains(&frame) && text.contains(x)) != shown {
            wrong.push(format!("{at} / {who} / {name} / {event}: expected {shown}, got {text:?}"));
        }
    }
}

/// A stream of a whole folder names the objects below it, so it carries an object's change and its delete only to
/// who may both read and list it. A stream of the object itself needs reading alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_stream_carries_an_object_only_to_who_may_read_and_list_it() {
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("ls");
        let _scratch = b.scratch(&tag);
        let plain = Rig::new(b.store.clone(), &tag, false, None).await;
        let governing = Rig::new(b.store.clone(), &tag, true, None).await;
        for r in rows() {
            let rig = if r.inheritance_on { &governing } else { &plain };
            let w = &rig.w;
            let root = w.root();
            let x = rig.arrange(&root, &r);
            // Anyone may open the stream; the root has no say over what is below the folder.
            w.plant(&root, Some("alice"), Some(r#"{"read":["public"]}"#), &[]);
            let mut open = Vec::new();
            for (caller, who) in CALLERS.into_iter().enumerate() {
                let want = r.want(caller);
                open.push(Open {
                    who,
                    folder: true,
                    shown: want == Get::Both,
                    frames: stream(w, who, &root, true).await,
                });
                if want.reads() {
                    open.push(Open { who, folder: false, shown: true, frames: stream(w, who, &x, false).await });
                }
            }
            let at = format!("[{}] {}", b.name, r.name);
            // An event is judged when it is read, so the change is read before the object goes.
            w.st.event_bus.publish(&x, "onChange", &json!({"object": x}).to_string());
            w.st.event_bus.publish(&root, "note", r#"{"step":"changed"}"#);
            check_frames(&mut open, &x, "onChange", true, r#""step":"changed""#, &at, &mut wrong).await;

            let deleter = if r.governed_by_folder() { "alice" } else { "carol" };
            let removed = req(w, "DELETE", &format!("/act/{x}"), deleter, &[], "").await;
            let deleted = removed.status == StatusCode::NO_CONTENT;
            // Nobody here may delete an object that no signed-in caller owns.
            if !deleted && r.owner == Some("carol") {
                wrong.push(format!("{at}: the delete answered {}", removed.brief()));
            }
            w.st.event_bus.publish(&root, "note", r#"{"step":"deleted"}"#);
            check_frames(&mut open, &x, "onDelete", deleted, r#""step":"deleted""#, &at, &mut wrong).await;
        }
    }
    assert!(wrong.is_empty(), "{} wrong streams:\n{}", wrong.len(), wrong.join("\n"));
}
