//! Who may read an object that stores no `$policy`. One table of stored situations, and every
//! interface that decides a read must give the same answer.
//!
//! Situations are planted through the store, so a case does not depend on what the write path accepts.
//! Before a situation is asked, `x` is made public and every interface must answer yes, so a later "no"
//! is a decision about `x` and not a broken route. The SSE per-event gate is asked directly
//! (`event_read_gate`, which live streams and subscriptions both call), so no case waits on a timer.
//!
//! The verb and hook columns need the JS runner (`RESTACT_REQUIRE_JS=1` makes its absence a failure).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{Attrs, BlobPin, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::tests::require_artifact::{missing, Artifact};
use crate::wasm_exec::{registrant_principal, WasmtimeExecutor};
use crate::Principal;

const FEATURE: &str = "object-read-inheritance";
const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// `carol` creates `x`, `alice` the folders above it, and `dave` is named only by a member of `x`.
const CALLERS: [&str; 5] = ["carol", "bob", "anonymous", "alice", "dave"];
const Y: bool = true;
const N: bool = false;
type Want = [bool; 5];

const EVERYONE: Want = [Y, Y, Y, Y, Y];
const OWNER_ONLY: Want = [Y, N, N, N, N];
const NOBODY: Want = [N, N, N, N, N];

const DOWN_PUBLIC: &str = r#"{"read":["public"],"inherit":["read"]}"#;
const UNPARSEABLE: &str = "{not json";
const PROBE: &str = r#"function invoke(i){
  var a = JSON.parse(i);
  if (a.op === "get")   { return "got:" + obj.getAt(a.p, "k"); }
  if (a.op === "query") { return JSON.stringify(obj.query({prefix: a.p, limit: 50})); }
  if (a.op === "shape") { return "shape:," + obj.shapeAt(a.p).properties.join(",") + ","; }
  if (a.op === "set")   { obj.setAt(a.p, "k", "taken"); return "wrote"; }
  if (a.op === "del")   { obj.deleteAt(a.p); return "deleted"; }
  return "noop";
}"#;

#[derive(Clone, Copy, PartialEq)]
enum Broken {
    Nothing,
    /// A record above holds no rule that can be read.
    Malformed,
    /// The store fails to read `f/g`.
    StoreFault,
}

#[derive(Clone)]
struct Row {
    name: &'static str,
    inheritance_on: bool,
    f: Option<&'static str>,
    g: Option<&'static str>,
    x_policy: Option<&'static str>,
    x_owner: Option<&'static str>,
    /// Members of `f` and of `x` named `reader`.
    f_reader: Option<&'static str>,
    x_reader: Option<&'static str>,
    /// The stored `$owner` of `f` or of `x` is a number.
    f_owner_number: bool,
    x_owner_number: bool,
    broken: Broken,
    want: Want,
}

fn row(name: &'static str, f: Option<&'static str>, g: Option<&'static str>, want: Want) -> Row {
    Row {
        name,
        inheritance_on: false,
        f,
        g,
        x_policy: None,
        x_owner: Some("carol"),
        f_reader: None,
        x_reader: None,
        f_owner_number: false,
        x_owner_number: false,
        broken: Broken::Nothing,
        want,
    }
}

impl Row {
    fn x_owned_by(mut self, owner: Option<&'static str>) -> Row {
        self.x_owner = owner;
        self
    }
    fn x_policy(mut self, p: &'static str) -> Row {
        self.x_policy = Some(p);
        self
    }
    fn readers(mut self, f: &'static str, x: &'static str) -> Row {
        (self.f_reader, self.x_reader) = (Some(f), Some(x));
        self
    }
    fn inheritance_on(mut self) -> Row {
        self.inheritance_on = true;
        self
    }
    fn f_owner_number(mut self) -> Row {
        self.f_owner_number = true;
        self
    }
    fn x_owner_number(mut self) -> Row {
        self.x_owner_number = true;
        self
    }
    fn broken(mut self, b: Broken) -> Row {
        self.broken = b;
        self
    }
    /// Who may write `x` in this situation; `None` when no signed-in caller may.
    fn writer(&self) -> Option<&'static str> {
        // With folder rules on a write needs the folders, so none is made where one cannot be read.
        if self.x_owner_number || (self.inheritance_on && self.broken != Broken::Nothing) {
            return None;
        }
        // Under a folder rule its owner writes, not the owner of `x`.
        if self.inheritance_on && self.f.is_some_and(|f| f.contains(r#""inherit":true"#)) {
            return Some("alice");
        }
        self.x_owner.filter(|o| *o != "anonymous")
    }
}

#[rustfmt::skip]
fn rows() -> Vec<Row> {
    // Columns: carol, bob, anonymous, alice, dave.
    vec![
        row("no rule anywhere", None, None, OWNER_ONLY),
        row("no rule, anonymous owns x", None, None, EVERYONE).x_owned_by(Some("anonymous")),
        row("no rule, x has no owner", None, None, EVERYONE).x_owned_by(None),
        row("f hands down public", Some(DOWN_PUBLIC), None, EVERYONE),
        row("f hands down owner and sub:bob",
            Some(r#"{"read":["owner","sub:bob"],"inherit":["read"]}"#), None, [Y, Y, N, Y, N]),
        row("f hands down prop:reader",
            Some(r#"{"read":["owner","prop:reader"],"inherit":["read"]}"#), None, [Y, Y, N, Y, N])
            .readers("bob", "dave"),
        row("hand-down, anonymous owns x, list owner",
            Some(r#"{"read":["owner"],"inherit":["read"]}"#), None, [N, N, N, Y, N])
            .x_owned_by(Some("anonymous")),
        row("hand-down, anonymous owns x, list owner and sub:bob",
            Some(r#"{"read":["owner","sub:bob"],"inherit":["read"]}"#), None, [N, Y, N, Y, N])
            .x_owned_by(Some("anonymous")),
        row("hand-down, anonymous owns x, list public", Some(DOWN_PUBLIC), None, EVERYONE)
            .x_owned_by(Some("anonymous")),
        row("f/g has a rule without inherit",
            Some(DOWN_PUBLIC), Some(r#"{"read":["owner"]}"#), OWNER_ONLY),
        row("f/g is public without inherit",
            Some(DOWN_PUBLIC), Some(r#"{"read":["public"]}"#), OWNER_ONLY),
        row("f/g hands down more than f",
            Some(r#"{"read":["owner"],"inherit":["read"]}"#), Some(DOWN_PUBLIC), EVERYONE),
        row("f/g hands down less than f",
            Some(DOWN_PUBLIC), Some(r#"{"read":["sub:bob"],"inherit":["read"]}"#), [Y, Y, N, N, N]),
        row("x has its own rule, f hands down public",
            Some(DOWN_PUBLIC), None, OWNER_ONLY).x_policy(r#"{"read":["owner"]}"#),
        row("x has its own rule naming another",
            Some(r#"{"read":["sub:bob"],"inherit":["read"]}"#), None, [N, N, N, N, Y])
            .x_policy(r#"{"read":["sub:dave"]}"#),
        row("folder rule beats a nearer hand-down, admits bob",
            Some(r#"{"inherit":true,"read":["owner","sub:bob"]}"#), Some(DOWN_PUBLIC), [N, Y, N, Y, N])
            .inheritance_on(),
        row("folder rule beats a nearer hand-down, owner alone",
            Some(r#"{"inherit":true,"read":["owner"]}"#), Some(DOWN_PUBLIC), [N, N, N, Y, N])
            .inheritance_on(),
        row("folder rules on, no anchor, f hands down sub:bob",
            Some(r#"{"read":["sub:bob"],"inherit":["read"]}"#), None, [Y, Y, N, N, N])
            .inheritance_on(),
        // The owner of x reads it whatever a folder says, so no folder has to be read for that.
        row("unparseable deciding rule", Some(DOWN_PUBLIC), Some(UNPARSEABLE), OWNER_ONLY)
            .broken(Broken::Malformed),
        row("store fault on the deciding folder",
            Some(DOWN_PUBLIC), Some(DOWN_PUBLIC), OWNER_ONLY)
            .broken(Broken::StoreFault),
        row("folder rules on, unparseable folder above", Some(DOWN_PUBLIC), Some(UNPARSEABLE), NOBODY)
            .inheritance_on()
            .broken(Broken::Malformed),
        row("folder rules on, store fault above", Some(DOWN_PUBLIC), Some(DOWN_PUBLIC), NOBODY)
            .inheritance_on()
            .broken(Broken::StoreFault),
        row("x has a non-string owner", Some(DOWN_PUBLIC), None, NOBODY).x_owner_number(),
        row("the handing folder has a non-string owner", Some(DOWN_PUBLIC), None, OWNER_ONLY)
            .f_owner_number()
            .broken(Broken::Malformed),
        row("f stores inherit true, folder rules off",
            Some(r#"{"inherit":true,"read":["public"]}"#), None, OWNER_ONLY),
    ]
}

pub(super) fn principal(who: &str) -> Principal {
    match who {
        "anonymous" => Principal::anonymous(),
        s => registrant_principal(s),
    }
}

pub(super) fn runner() -> Option<String> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    missing(Artifact::Js, "js-runner");
    None
}

pub(super) struct World {
    pub(super) st: Arc<AppState>,
    pub(super) store: Arc<FaultStore>,
    tag: String,
    next: AtomicUsize,
    verbs: bool,
}

impl World {
    pub(super) async fn new(inner: Arc<dyn Store>, tag: &str, inheritance_on: bool, runner: Option<&str>) -> World {
        World::signing_in(inner, tag, inheritance_on, runner, Some(SECRET)).await
    }

    /// `secret` is `None` for a host without sign-in.
    async fn signing_in(
        inner: Arc<dyn Store>,
        tag: &str,
        inheritance_on: bool,
        runner: Option<&str>,
        secret: Option<&[u8]>,
    ) -> World {
        let store = FaultStore::new(inner);
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_policy_inheritance(inheritance_on);
        let bus = exec.event_bus();
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), secret.map(<[u8]>::to_vec), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store.clone();
        st.event_bus = bus;
        st.policy_inheritance = inheritance_on;
        st.mcp_enabled = true;
        let st = Arc::new(st);
        let tag = format!("{tag}{}", if inheritance_on { "i" } else { "p" });
        let w = World { st, store, tag, next: AtomicUsize::new(0), verbs: runner.is_some() };
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&w.st, r);
            w.deploy("alice", &format!("{}:go", w.tag), PROBE).await;
        }
        w
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        who: &str,
        extra: &[(&str, &str)],
        body: &str,
    ) -> (StatusCode, String) {
        let mut b = Request::builder().method(method).uri(uri);
        if who != "anonymous" {
            b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
        }
        if !body.is_empty() && !extra.iter().any(|(k, _)| *k == "content-type") {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        // An open event stream has no end to read.
        if extra.iter().any(|(_, v)| *v == "text/event-stream") && status == StatusCode::OK {
            return (status, String::new());
        }
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    pub(super) async fn deploy(&self, who: &str, route: &str, src: &str) {
        self.deploy_for(who, route, src, "public").await;
    }

    async fn deploy_for(&self, who: &str, route: &str, src: &str, exec: &str) {
        let uri = format!(
            "/act/modules?verb={route}&kind=action&exec={exec}&object=allow&lang=text/javascript&wall_ms=30000"
        );
        let (s, b) = self.send("POST", &uri, who, &[("content-type", "text/javascript")], src).await;
        assert_eq!(s, StatusCode::CREATED, "deploy {route}: {b}");
    }

    pub(super) fn root(&self) -> String {
        format!("{}n{}", self.tag, self.next.fetch_add(1, Ordering::Relaxed))
    }

    pub(super) fn plant(&self, path: &str, owner: Option<&str>, policy: Option<&str>, members: &[(&str, &str)]) {
        let mut m = Attrs::new();
        for (k, v) in members {
            m.insert((*k).to_string(), Value::from(*v));
        }
        if let Some(o) = owner {
            m.insert("$owner".to_string(), Value::from(o));
        }
        if let Some(p) = policy {
            m.insert("$policy".to_string(), Value::from(p));
        }
        self.store.put_attrs(path, &m).expect("plant");
    }

    fn number_owner(&self, path: &str) {
        let mut stored = self.store.get_attrs(path).expect("read");
        stored.insert("$owner".to_string(), Value::from(7));
        self.store.put_attrs(path, &stored).expect("plant");
    }

    /// Plants `f`, `f/g` and `f/g/x` of `r` under `root`, and beside `x` an object `b` like it that also holds
    /// a binary value; returns the path of `x`.
    fn arrange(&self, root: &str, r: &Row) -> String {
        let f_members: Vec<(&str, &str)> = r.f_reader.map(|v| ("reader", v)).into_iter().collect();
        self.plant(&format!("{root}/f"), Some("alice"), r.f, &f_members);
        self.plant(&format!("{root}/f/g"), Some("alice"), r.g, &[]);
        let x = format!("{root}/f/g/x");
        let marker = format!("mark-{root}");
        let mut members = vec![("k", marker.as_str())];
        members.extend(r.x_reader.map(|v| ("reader", v)));
        self.plant(&x, r.x_owner, r.x_policy, &members);

        let b = format!("{root}/f/g/b");
        let sha = crate::store::sha256_hex(marker.as_bytes());
        let pin = BlobPin { scope: "rr".into(), tree: "t".into() };
        self.store.put_data_blob(&sha, marker.as_bytes(), &pin).expect("blob");
        let size = marker.len().to_string();
        members.extend([("$blob", sha.as_str()), ("$blob-type", "text/plain"), ("$blob-size", size.as_str())]);
        self.plant(&b, r.x_owner, r.x_policy, &members);

        if r.x_owner_number {
            self.number_owner(&x);
            self.number_owner(&b);
        }
        if r.f_owner_number {
            self.number_owner(&format!("{root}/f"));
        }
        x
    }

    /// Makes `x` readable by everyone; returns the attributes to put back.
    fn open_up(&self, x: &str) -> Attrs {
        let stored = self.store.get_attrs(x).expect("read x");
        let mut open = stored.clone();
        open.insert("$policy".to_string(), Value::from(r#"{"read":["public"]}"#));
        if open.get("$owner").is_some_and(|o| !o.is_string()) {
            open.insert("$owner".to_string(), Value::from("carol"));
        }
        self.store.put_attrs(x, &open).expect("open x");
        stored
    }

    async fn get(&self, who: &str, x: &str) -> (StatusCode, String) {
        self.send("GET", &format!("/act/{x}"), who, &[], "").await
    }

    async fn verb(&self, who: &str, op: &str, p: &str) -> (StatusCode, String) {
        let body = json!({"op": op, "p": p}).to_string();
        self.send("POST", &format!("/act/{}:go", self.tag), who, &[], &body).await
    }

    /// The `ETag` `who` is answered for `x`, if `x` is answered at all.
    async fn tag_of(&self, who: &str, x: &str) -> Option<String> {
        let mut request = Request::builder().uri(format!("/act/{x}"));
        if who != "anonymous" {
            request = request.header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
        }
        let response = crate::grants::test_router(&self.st)
            .oneshot(request.body(Body::empty()).expect("request"))
            .await
            .expect("response");
        response.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string)
    }

    /// What a subscribe to `x` answers `who`, and what the live gate answers for an event of it.
    async fn streams(&self, who: &str, x: &str) -> (StatusCode, bool) {
        let accept = [("accept", "text/event-stream")];
        let (s, _) = self.send("GET", &format!("/act/{x}"), who, &accept, "").await;
        let ev = self.st.event_bus.publish(x, "note", "{}");
        let gate = crate::registrations::event_read_gate(&*self.st.exec, &ev, &principal(who));
        (s, gate.is_ok())
    }

    /// Every interface's yes or no for `who` reading `x`, hooks and streams apart; `look` is a verb that whoever
    /// reads `x` may run.
    async fn ask(&self, who: &str, root: &str, x: &str, look: Option<&str>) -> Vec<(&'static str, bool)> {
        let marker = format!("mark-{root}");
        let (s, b) = self.get(who, x).await;
        let mut out = vec![("GET", s == StatusCode::OK && b.contains(&marker))];
        let uri = format!("/act/{x}");
        let (s, _) = self.send("HEAD", &uri, who, &[], "").await;
        out.push(("HEAD", s == StatusCode::OK));
        // The tag covers the stored `$policy`, so it is the one of the state being asked about. A caller answered
        // none asks with `*`, which matches whatever stands.
        let own = self.tag_of(who, x).await;
        let held = own.as_deref().unwrap_or("*");
        let (s, _) = self.send("GET", &uri, who, &[("if-none-match", held)], "").await;
        out.push(("If-None-Match", s == StatusCode::NOT_MODIFIED));
        let (s, b) = self.get(who, &format!("{root}/f/g/b")).await;
        out.push(("binary value", s == StatusCode::OK && b == marker));
        let (s, b) = self.send("GET", &format!("{uri}?meta=access"), who, &[], "").await;
        out.push(("meta=access", s == StatusCode::OK && b.contains(r#""read":true"#)));
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "get_object", "arguments": {"path": x}}});
        let extra = [
            ("host", "localhost"),
            ("accept", "application/json, text/event-stream"),
            ("mcp-protocol-version", "2025-11-25"),
        ];
        let (s, b) = self.send("POST", "/mcp", who, &extra, &call.to_string()).await;
        out.push(("mcp get_object", s == StatusCode::OK && b.contains(&marker)));

        // Asked just below the folder, so a page never loads the folder's own row.
        let below = format!("{root}/f/g/");
        let (s, b) = self.send("GET", &format!("/act?prefix={below}&pageSize=100"), who, &[], "").await;
        let listed = serde_json::from_str::<Value>(&b)
            .ok()
            .and_then(|v| v["objects"].as_array().map(|a| a.iter().any(|o| o["path"] == x)));
        out.push(("listing", s == StatusCode::OK && listed == Some(true)));

        if self.verbs {
            let (s, b) = self.verb(who, "get", x).await;
            out.push(("get-at", s == StatusCode::OK && b.contains(&marker)));
            let (s, b) = self.verb(who, "query", &below).await;
            out.push(("object.query", s == StatusCode::OK && b.contains(x)));
            let (s, b) = self.verb(who, "shape", x).await;
            out.push(("shape-at", s == StatusCode::OK && b.contains(",k,")));
        }
        if let Some(look) = look {
            let (s, _) = self.send("POST", &format!("/act/{look}"), who, &[], "{}").await;
            out.push(("readers:", s == StatusCode::OK));
        }
        out
    }
}

/// The interfaces other than hooks, for one row and one caller.
///
/// A replay floor that cannot be read refuses (ADR-0158 D5), so the owner's streams answer `503` under a folder
/// that cannot be read, while every other interface serves the owner without asking it.
async fn ask_direct(w: &World, r: &Row, caller: usize, at: &str, wrong: &mut Vec<String>) {
    let who = CALLERS[caller];
    let root = w.root();
    let look = w.verbs.then(|| format!("{root}rd:look"));
    if let Some(look) = &look {
        let src = r#"function invoke(i){ return "looked"; }"#;
        w.deploy_for("alice", look, src, "owner").await;
        // The deploy query takes no `readers:` matcher.
        let policy = json!({"read": ["owner"], "execute": [format!("readers:{root}/f/g/x")], "write": ["owner"]});
        let (s, b) = w
            .send(
                "PUT",
                &format!("/act/{look}/policy"),
                "alice",
                &[("content-type", "application/json")],
                &policy.to_string(),
            )
            .await;
        assert_eq!(s, StatusCode::NO_CONTENT, "policy of {look}: {b}");
    }
    let x = w.arrange(&root, r);
    let b = format!("{root}/f/g/b");
    let (stored, stored_b) = (w.open_up(&x), w.open_up(&b));
    // Under folder rules `?meta=access` answers `manage` from the folders above, so it cannot answer past one
    // that does not parse, whatever `x` says of its own readers.
    let unsure = r.inheritance_on && r.broken == Broken::Malformed;
    for (face, yes) in w.ask(who, &root, &x, look.as_deref()).await {
        let want = !(unsure && face == "meta=access");
        assert_eq!(yes, want, "{at} / {who} / {face}: control, x is public");
    }
    let streams = w.streams(who, &x).await;
    assert_eq!(streams, (StatusCode::OK, true), "{at} / {who} / streams: control, x is public");
    w.store.put_attrs(&x, &stored).expect("restore x");
    w.store.put_attrs(&b, &stored_b).expect("restore b");

    let injected = w.store.injected();
    if r.broken == Broken::StoreFault {
        w.store.fail_get_attrs(&format!("{root}/f/g"));
    }
    let answers = w.ask(who, &root, &x, look.as_deref()).await;
    let want = r.want[caller];
    for (face, got) in answers {
        if got != want {
            wrong.push(format!("{at} / {who} / {face}: expected {}, got {}", yn(want), yn(got)));
        }
    }
    // Counted before the streams, whose floor does read the folder.
    let asked = w.store.injected();
    let (status, live) = w.streams(who, &x).await;
    let floor_unread = r.broken != Broken::Nothing && want;
    let expected = match (floor_unread, want) {
        (true, _) => status == StatusCode::SERVICE_UNAVAILABLE && !live,
        (false, true) => status == StatusCode::OK && live,
        (false, false) => status != StatusCode::OK && !live,
    };
    if !expected {
        wrong.push(format!("{at} / {who} / streams: subscribe answered {status}, live gate {}", yn(live)));
    }
    if floor_unread {
        if asked != injected {
            wrong.push(format!("{at} / {who}: a folder was read for the owner of x"));
        }
    } else if r.broken != Broken::Nothing {
        if r.broken == Broken::StoreFault && w.store.injected() == injected {
            wrong.push(format!("{at} / {who}: the deciding folder was never read, so the fault did not fire"));
        }
        // It answers as when x's own policy cannot be read.
        let (status, _) = w.get(who, &x).await;
        let own = format!("{root}/own");
        if r.broken == Broken::StoreFault {
            w.plant(&own, Some("carol"), None, &[("k", "v")]);
            w.store.fail_get_attrs(&own);
        } else {
            w.plant(&own, Some("carol"), Some(UNPARSEABLE), &[("k", "v")]);
        }
        let (reference, _) = w.get(who, &own).await;
        if status != reference {
            wrong.push(format!("{at} / {who} / GET: answered {status}, an unreadable own policy answers {reference}"));
        }
    }
    w.store.heal();
}

/// A lifecycle hook is skipped unless its owner may read the object, so the owner of the hook is the caller.
async fn ask_hook(w: &World, r: &Row, caller: usize, at: &str, wrong: &mut Vec<String>) {
    let who = CALLERS[caller];
    // Anonymous owns no hook, and no signed-in caller can write an ownerless or anonymous-owned x.
    let (Some(writer), Some(owner)) = (r.writer(), r.x_owner) else { return };
    if who == "anonymous" || !w.verbs {
        return;
    }
    let root = w.root();
    let hits = format!("{root}mk/hits");
    let src =
        format!(r#"function invoke(i){{ try {{ obj.setAt("{hits}", "hit", "yes"); }} catch (e) {{}} return "ran"; }}"#);
    // Deployed before anything is planted, so no rule of the row bears on the deploy.
    w.deploy(who, &format!("{root}/f/g/{{id}}:onChange"), &src).await;
    let x = w.arrange(&root, r);
    let fired = || w.store.get_attrs(&hits).expect("hits").contains_key("hit");

    let stored = w.open_up(&x);
    let (s, b) = w.send("PUT", &format!("/act/{x}"), owner, &[], r#"{"k":"one"}"#).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{at} / {who} / hook control write: {b}");
    assert!(fired(), "{at} / {who} / hook: control failed, the hook did not fire for a public x");
    w.store.delete_attrs(&hits).expect("clear hits");
    w.store.put_attrs(&x, &stored).expect("restore x");

    if r.broken == Broken::StoreFault {
        w.store.fail_get_attrs(&format!("{root}/f/g"));
    }
    let (s, b) = w.send("PUT", &format!("/act/{x}"), writer, &[], r#"{"k":"two"}"#).await;
    let got = fired();
    w.store.heal();
    if s != StatusCode::NO_CONTENT {
        wrong.push(format!("{at} / {who} / hook: not asked, the write by {writer} answered {s} {b}"));
    } else if got != r.want[caller] {
        wrong.push(format!("{at} / {who} / hook: expected {}, got {}", yn(r.want[caller]), yn(got)));
    }
}

fn yn(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

pub(super) fn tag_for(prefix: &str) -> String {
    uniq(prefix).chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_interface_agrees_on_who_may_read_an_object_without_a_rule() {
    let runner = runner();
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("rr");
        let _scratch = b.scratch(&tag);
        let plain = World::new(b.store.clone(), &tag, false, runner.as_deref()).await;
        let inheriting = World::new(b.store.clone(), &tag, true, runner.as_deref()).await;
        for r in rows() {
            let w = if r.inheritance_on { &inheriting } else { &plain };
            let at = format!("[{}] {}", b.name, r.name);
            for caller in 0..CALLERS.len() {
                ask_direct(w, &r, caller, &at, &mut wrong).await;
                ask_hook(w, &r, caller, &at, &mut wrong).await;
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong cells:\n{}", wrong.len(), wrong.join("\n"));
}

/// Handing down grants reading and nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_from_above_cannot_write_delete_or_set_the_policy() {
    let runner = runner();
    for b in backends() {
        let n = b.name;
        let tag = tag_for("rw");
        let _scratch = b.scratch(&tag);
        let w = World::new(b.store.clone(), &tag, false, runner.as_deref()).await;
        let root = w.root();
        let x = w.arrange(&root, &row("hand-down", Some(DOWN_PUBLIC), None, EVERYONE));
        let before = w.store.get_attrs(&x).expect("x");
        let uri = format!("/act/{x}");

        // `alice` owns the folders, `bob` only reads through them.
        for who in ["bob", "alice"] {
            assert_eq!(w.get(who, &x).await.0, StatusCode::OK, "[{n}] control: {who} reads x");
            for body in [r#"{"k":"taken"}"#, r#"{"$policy":{"read":["public"],"write":["public"]}}"#] {
                let (s, t) = w.send("PUT", &uri, who, &[], body).await;
                assert_eq!(s, StatusCode::FORBIDDEN, "[{n}] {who} PUT {body}: {t}");
            }
            let (s, t) = w.send("DELETE", &uri, who, &[], "").await;
            assert_eq!(s, StatusCode::FORBIDDEN, "[{n}] {who} DELETE: {t}");
            if w.verbs {
                for op in ["set", "del"] {
                    let (s, t) = w.verb(who, op, &x).await;
                    assert_eq!(s, StatusCode::FORBIDDEN, "[{n}] {who} verb {op}: {t}");
                }
            }
        }
        assert_eq!(w.store.get_attrs(&x).expect("x"), before, "[{n}] x is untouched");
        let (s, t) = w.send("PUT", &uri, "carol", &[], r#"{"k":"mine"}"#).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{n}] control: the owner writes: {t}");
    }
}

/// `?meta=policy` names the folder in `readFrom` only when the readers come from it, and only to who may
/// set the policy of `x`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn meta_policy_names_the_folder_the_readers_come_from() {
    let bob = r#"{"read":["owner","sub:bob"],"inherit":["read"]}"#;
    // (row, the folder named, the `read` list shown)
    let cases: Vec<(Row, Option<&str>, Value)> = vec![
        (row("f hands down", Some(bob), None, EVERYONE), Some("f"), json!(["owner", "sub:bob"])),
        (
            row("the nearer folder decides", Some(DOWN_PUBLIC), Some(bob), EVERYONE),
            Some("f/g"),
            json!(["owner", "sub:bob"]),
        ),
        (row("no folder rule", None, None, OWNER_ONLY), None, json!(["owner"])),
        (row("f/g closes", Some(DOWN_PUBLIC), Some(r#"{"read":["public"]}"#), OWNER_ONLY), None, json!(["owner"])),
        (
            row("x has its own rule", Some(DOWN_PUBLIC), None, OWNER_ONLY).x_policy(r#"{"read":["sub:dave"]}"#),
            None,
            json!(["sub:dave"]),
        ),
        (
            row("a folder rule governs", Some(r#"{"inherit":true,"read":["public"]}"#), Some(DOWN_PUBLIC), EVERYONE)
                .inheritance_on(),
            None,
            json!(["public"]),
        ),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        let tag = tag_for("rm");
        let _scratch = b.scratch(&tag);
        let plain = World::new(b.store.clone(), &tag, false, None).await;
        let inheriting = World::new(b.store.clone(), &tag, true, None).await;
        for (r, folder, read) in &cases {
            let w = if r.inheritance_on { &inheriting } else { &plain };
            let root = w.root();
            let x = w.arrange(&root, r);
            let at = format!("[{}] {}", b.name, r.name);
            // Under a folder rule its owner sets the policy, not the owner of x.
            let manager = if r.inheritance_on { "alice" } else { "carol" };
            let uri = format!("/act/{x}?meta=policy");

            let (s, t) = w.send("GET", &uri, manager, &[], "").await;
            if s != StatusCode::OK {
                wrong.push(format!("{at}: {manager} reading the policy answered {s} {t}"));
                continue;
            }
            let v: Value = serde_json::from_str(&t).expect("policy JSON");
            let want_from = folder.map(|f| json!(format!("{root}/{f}")));
            if v.get("readFrom") != want_from.as_ref() {
                wrong.push(format!("{at}: readFrom is {:?}, expected {want_from:?}", v.get("readFrom")));
            }
            if &v["read"] != read {
                wrong.push(format!("{at}: read is {}, expected {read}", v["read"]));
            }
            assert_eq!(v["owner"], "carol", "{at}: `owner` stays the owner of x: {t}");

            for who in ["bob", "anonymous", "alice", "carol"].into_iter().filter(|w| *w != manager) {
                let (s, t) = w.send("GET", &uri, who, &[], "").await;
                assert_eq!(s, StatusCode::NOT_FOUND, "{at}: {who} may not set the policy: {t}");
                assert!(!t.contains("readFrom"), "{at}: {who}: {t}");
            }
        }
    }
    assert!(wrong.is_empty(), "{} wrong answers:\n{}", wrong.len(), wrong.join("\n"));
}

/// With folder rules off nothing above decides who writes, so a permitted write reads no folder. A refused
/// writer is answered by whether they may read, which the folders do decide.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_permitted_write_reads_no_folder() {
    let closed = r#"{"read":["owner"],"inherit":["read"]}"#;
    for b in backends() {
        let n = b.name;
        for signing_in in [false, true] {
            let tag = tag_for("rv");
            let _scratch = b.scratch(&tag);
            let secret = signing_in.then_some(SECRET);
            let w = World::signing_in(b.store.clone(), &tag, false, None, secret).await;
            let root = w.root();
            let x = w.arrange(&root, &row("open", Some(closed), None, EVERYONE).x_owned_by(Some("anonymous")));
            let uri = format!("/act/{x}");
            let folders = [format!("{root}/f/g"), format!("{root}/f")];
            let fail = || folders.iter().for_each(|f| w.store.fail_get_attrs(f));
            if !signing_in {
                fail();
                let before = w.store.injected();
                for kind in ["application/json", "text/plain"] {
                    let extra = [("content-type", kind)];
                    let (s, t) = w.send("PUT", &uri, "anonymous", &extra, r#"{"k":"new"}"#).await;
                    assert!(s.is_success(), "[{n}] {kind}: {s} {t}");
                }
                assert_eq!(w.store.injected(), before, "[{n}] a folder was read for a permitted write");
                continue;
            }
            for (who, want) in [("bob", StatusCode::NOT_FOUND), ("alice", StatusCode::FORBIDDEN)] {
                let (s, t) = w.send("PUT", &uri, who, &[], r#"{"k":"new"}"#).await;
                assert_eq!(s, want, "[{n}] {who}: {t}");
                fail();
                let (s, t) = w.send("PUT", &uri, who, &[], r#"{"k":"new"}"#).await;
                w.store.heal();
                assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "[{n}] {who}, folders unreadable: {t}");
            }
        }
    }
}

#[tokio::test]
async fn the_host_advertises_object_read_inheritance() {
    for b in backends() {
        for inheritance_on in [false, true] {
            let w = World::new(b.store.clone(), &tag_for("rt"), inheritance_on, None).await;
            let doc = crate::discovery::service_config_json(&w.st);
            let features = doc["features"].as_array().expect("features");
            assert!(features.iter().any(|f| f == FEATURE), "[{}] {FEATURE} is missing: {features:?}", b.name);
        }
    }
}
