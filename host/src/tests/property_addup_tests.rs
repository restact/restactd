//! Declarations of one property name that match at the level where resolution stops apply together
//! (ADR-0220): every read and write list must admit the caller and one `final` is enough; `instance`
//! beats `shared`; `inherit` and `default` come from the most specific declaration of that scope.
//! Behaviour only: the data plane, a verb's `object` capability and the stored attributes. A call makes
//! at most one write, and what it did is read from the store.

use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::ObjectBinding;
use crate::tests::grants_tests::{backends, token, token_with, uniq, Backend, SECRET};
use crate::wasm_exec::{NativeCtx, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// Owns the namespace object, so it is the higher of the two verb owners.
const HI: &str = "hi-owner-a9";
const LO: &str = "lo-owner-a9";
/// Owns the data objects and neither verb.
const OWN: &str = "obj-owner-a9";

const WIDE: &str = "c-wide";
const SPEC: &str = "c-spec";
const BOTH: &str = "c-both";
const NONE: &str = "c-none";
const CALLERS: [&str; 4] = [WIDE, SPEC, BOTH, NONE];
const ADMIT_WIDE: [&str; 2] = ["sub:c-wide", "sub:c-both"];
const ADMIT_SPEC: [&str; 2] = ["sub:c-spec", "sub:c-both"];
const PUBLIC: [&str; 1] = ["public"];
const OWNER: [&str; 1] = ["owner"];

/// One script for every verb: each call does one operation.
const PROBE: &str = r#"function invoke(i) {
  const a = JSON.parse(i);
  const out = (v) => JSON.stringify({ v: v === undefined ? null : v });
  if (a.op === "get") return out(obj.get(a.n));
  if (a.op === "getAt") return out(obj.getAt(a.p, a.n));
  if (a.op === "shape") return out(obj.shape().properties);
  if (a.op === "shapeAt") return out(obj.shapeAt(a.p).properties);
  if (a.op === "query") {
    const q = { prefix: a.p };
    if (a.order) q.orderBy = a.order;
    if (a.key) q.predicate = { key: a.key, value: a.value };
    return out(obj.query(q).objects.map((r) => ({ path: r.path, order: r.orderValue, props: r.properties })));
  }
  if (a.op === "set") obj.set(a.n, a.v);
  if (a.op === "setGet") { obj.set(a.n, a.v); return out(obj.get(a.n)); }
  if (a.op === "setAt") obj.setAt(a.p, a.n, a.v);
  if (a.op === "setAtIf") obj.setAtIf(a.p, a.n, a.v, a.x);
  if (a.op === "remove") obj.remove(a.n);
  if (a.op === "removeAt") obj.removeAt(a.p, a.n);
  if (a.op === "setSet") { obj.set(a.n, "a"); obj.set(a.n, "b"); }
  if (a.op === "setRemove") { obj.set(a.n, "a"); obj.remove(a.n); }
  if (a.op === "atAt") { obj.setAt(a.p, a.n, "a"); obj.setAt(a.p, a.n, "b"); }
  if (a.op === "atRemoveAt") { obj.setAt(a.p, a.n, "a"); obj.removeAt(a.p, a.n); }
  if (a.op === "deleteSet") { obj.delete(); obj.set(a.n, a.v); }
  if (a.op === "createAt") { obj.set(a.o, "x"); return out({ get: obj.get(a.n), at: obj.getAt(obj.path(), a.n) }); }
  return out("ok");
}"#;

fn runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "no js-runner at {}", p.display());
    eprintln!("  (skip) js-runner unavailable");
    None
}

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

/// Who saves which declaration. Two owners save the lower one first, the order the save check accepts.
#[derive(Clone, Copy, Debug)]
enum Arr {
    HigherWide,
    HigherSpec,
    OneOwnerWideFirst,
    OneOwnerSpecFirst,
}

impl Arr {
    const ALL: [Arr; 4] = [Arr::HigherWide, Arr::HigherSpec, Arr::OneOwnerWideFirst, Arr::OneOwnerSpecFirst];
    const TWO: [Arr; 2] = [Arr::HigherWide, Arr::HigherSpec];

    fn owners(self) -> (&'static str, &'static str) {
        match self {
            Arr::HigherWide => (HI, LO),
            Arr::HigherSpec => (LO, HI),
            _ => (HI, HI),
        }
    }

    fn wide_first(self) -> bool {
        matches!(self, Arr::HigherSpec | Arr::OneOwnerWideFirst)
    }
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    ns: String,
    ctx: String,
    /// Holds the backend's temporary directory.
    _backend: Backend,
}

type Register = Box<dyn Fn(&WasmtimeExecutor, &str)>;

fn fixtures_with(atomic: bool, register: &Register) -> Vec<Fx> {
    fixtures_on(backends(), atomic, register)
}

fn fixtures_on(backends: Vec<Backend>, atomic: bool, register: &Register) -> Vec<Fx> {
    let Some(runner) = runner() else { return Vec::new() };
    backends
        .into_iter()
        .map(|be| {
            let ns: String = uniq("au").chars().filter(char::is_ascii_alphanumeric).collect();
            let mut exec = WasmtimeExecutor::new(be.store.clone()).expect("executor");
            exec.set_atomic_invocation(atomic);
            register(&exec, &ns);
            let exec = Arc::new(exec);
            let st = crate::tests::http_tests::mk_state_bound(
                exec.clone(),
                Some(SECRET.to_vec()),
                Default::default(),
                ObjectBinding::Implicit,
            );
            let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
            st.store = be.store.clone();
            let st = Arc::new(st);
            crate::bootstrap::bootstrap_js_runner(&st, &runner);
            let ctx = format!("{}{}", be.name, if atomic { "/atomic" } else { "" });
            Fx { st, exec, ns, ctx, _backend: be }
        })
        .collect()
}

fn fixtures(atomic: bool) -> Vec<Fx> {
    let nothing: Register = Box::new(|_, _| {});
    fixtures_with(atomic, &nothing)
}

fn name(n: &str) -> String {
    uniq(n).replace('-', "_")
}

fn rule(n: &str, read: &[&str], write: &[&str]) -> Value {
    json!({"name": n, "acl": {"read": read, "write": write}})
}

fn with(mut decl: Value, member: &str, v: Value) -> Value {
    decl[member] = v;
    decl
}

fn shared(n: &str, read: &[&str], write: &[&str]) -> Value {
    with(rule(n, read, write), "scope", json!("shared"))
}

fn short(caller: &str) -> String {
    caller.replace('-', "")
}

impl Fx {
    async fn req(&self, tok: &str, method: &str, uri: &str, ct: &str, body: String) -> R {
        let req = Request::builder()
            .method(method)
            .uri(uri.replace('{', "%7B").replace('}', "%7D"))
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, ct)
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .body(Body::from(body))
            .expect("request");
        let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        R { status, text, json }
    }

    async fn put_json(&self, who: &str, uri: &str, v: Value) -> R {
        self.req(&token(who), "PUT", uri, "application/json", v.to_string()).await
    }

    async fn get(&self, who: &str, uri: &str) -> R {
        self.req(&token(who), "GET", uri, "application/json", String::new()).await
    }

    fn path(&self, leaf: &str) -> String {
        format!("{}/{leaf}", self.ns)
    }

    /// `owner` creates `path`, readable by all and writable by itself and `writers`.
    async fn object(&self, owner: &str, path: &str, writers: &[&str]) {
        let mut write = vec!["owner".to_string()];
        write.extend(writers.iter().map(|w| format!("sub:{w}")));
        let body = json!({"$policy": {"read": ["public"], "write": write, "delete": ["owner"]}});
        let r = self.put_json(owner, &format!("/act/{path}"), body).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup object {path}: {}", self.ctx, r.text);
    }

    async fn data_object(&self, leaf: &str) {
        let writers = [WIDE, SPEC, BOTH, NONE, LO, HI, "c-ed", "c-all"];
        self.object(OWN, &self.path(leaf), &writers).await;
    }

    /// The namespace object (HI's) and the data objects `sub` and `other` (OWN's).
    async fn tree(&self) {
        self.object(HI, &self.ns, &[LO, OWN]).await;
        self.data_object("sub").await;
        self.data_object("other").await;
    }

    async fn deploy(&self, who: &str, route: &str) {
        let uri = format!(
            "/act/modules?verb={route}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000"
        );
        let r = self.req(&token(who), "POST", &uri, "text/javascript", PROBE.to_string()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup deploy {route}: {}", self.ctx, r.text);
    }

    async fn declare(&self, who: &str, route: &str, decls: Vec<Value>) {
        let r = self.put_json(who, &format!("/act/{route}/props"), json!({"dataProperties": decls})).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] setup props {route}: {}", self.ctx, r.text);
    }

    /// The probe verbs: bound to `sub`, to `other`, and `sub`'s `:set` accessor (PATCH).
    async fn probes(&self) {
        for route in ["sub:probe", "other:probe", "sub:set"] {
            self.deploy(HI, &self.path(route)).await;
        }
    }

    /// `ns/{id}:wide` and `ns/sub:spec` with their declarations, owned and ordered as `arr` says.
    async fn pair(&self, arr: Arr, wide: Vec<Value>, spec: Vec<Value>) {
        let (wo, so) = arr.owners();
        let (w, s) = (self.path("{id}:wide"), self.path("sub:spec"));
        self.deploy(wo, &w).await;
        self.deploy(so, &s).await;
        if arr.wide_first() {
            self.declare(wo, &w, wide).await;
            self.declare(so, &s, spec).await;
        } else {
            self.declare(so, &s, spec).await;
            self.declare(wo, &w, wide).await;
        }
    }

    /// Store members directly, whatever the rules in force say.
    fn seed(&self, path: &str, members: &[(String, &str)]) {
        let mut attrs = self.st.store.get_attrs(path).expect("store read");
        for (k, v) in members {
            attrs.insert(k.clone(), Value::from(*v));
        }
        self.st.store.put_attrs(path, &attrs).expect("seed");
    }

    fn stored(&self, path: &str, n: &str) -> Option<Value> {
        self.st.store.get_attrs(path).expect("store read").get(n).cloned()
    }

    /// One probe operation, answer not judged.
    async fn probe(&self, tok: &str, route: &str, op: Value) -> R {
        self.req(tok, "POST", &format!("/act/{}", self.path(route)), "text/plain", op.to_string()).await
    }

    /// The `v` of a probe's read, which must answer `200`: a failed call is not a hidden value.
    async fn peek(&self, tok: &str, route: &str, op: Value) -> Value {
        let r = self.probe(tok, route, op.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {route} {op}: {}", self.ctx, r.text);
        r.json["v"].clone()
    }

    /// What `who` reads of `sub`'s `n` through each surface that returns a value.
    async fn read_value(&self, who: &str, n: &str) -> Vec<(&'static str, Value)> {
        let (t, sub) = (token(who), self.path("sub"));
        let get = self.get(who, &format!("/act/{sub}")).await;
        assert_eq!(get.status, StatusCode::OK, "[{}] GET {sub}: {}", self.ctx, get.text);
        let list = self.get(who, &format!("/act?prefix={}/&readMask={n}", self.ns)).await;
        assert_eq!(list.status, StatusCode::OK, "[{}] listing: {}", self.ctx, list.text);
        let entry = list.json["objects"].as_array().and_then(|a| a.iter().find(|e| e["path"] == sub.as_str()));
        let listed = entry.map(|e| e["values"][n].clone()).unwrap_or_default();
        let bound = self.peek(&t, "sub:probe", json!({"op": "get", "n": n})).await;
        let at = self.peek(&t, "other:probe", json!({"op": "getAt", "p": sub, "n": n})).await;
        let rows = self.peek(&t, "other:probe", json!({"op": "query", "p": format!("{}/", self.ns)})).await;
        let row = rows.as_array().and_then(|a| a.iter().find(|r| r["path"] == sub.as_str()));
        let queried = row.map(|r| r["props"][n].clone()).unwrap_or_default();
        vec![("GET", get.json[n].clone()), ("listing", listed), ("get", bound), ("get-at", at), ("query", queried)]
    }

    /// Bound `get` through the two verbs that declare `n`: their frames load inherited values up front.
    async fn declaring_get(&self, who: &str, n: &str) -> Vec<(&'static str, Value)> {
        let (t, op) = (token(who), json!({"op": "get", "n": n}));
        let spec = self.peek(&t, "sub:spec", op.clone()).await;
        let wide = self.peek(&t, "sub:wide", op).await;
        vec![("get via sub:spec", spec), ("get via sub:wide", wide)]
    }

    /// The surfaces that only say whether `n` (holding `v`) is there for `who`.
    async fn read_presence(&self, who: &str, n: &str, v: &str) -> Vec<(&'static str, bool)> {
        let (t, sub) = (token(who), self.path("sub"));
        let prefix = format!("{}/", self.ns);
        let has = |list: &Value| list.as_array().is_some_and(|a| a.iter().any(|e| e == n));
        let row_at = |rows: &Value| rows.as_array().is_some_and(|a| a.iter().any(|r| r["path"] == sub.as_str()));
        let filtered = self.get(who, &format!("/act?prefix={prefix}&filter={n}%3D{v}")).await;
        assert_eq!(filtered.status, StatusCode::OK, "[{}] filter: {}", self.ctx, filtered.text);
        let shape = self.peek(&t, "sub:probe", json!({"op": "shape"})).await;
        let shape_at = self.peek(&t, "other:probe", json!({"op": "shapeAt", "p": sub})).await;
        let q = json!({"op": "query", "p": prefix, "key": n, "value": v});
        let pred = self.peek(&t, "other:probe", q).await;
        let q = json!({"op": "query", "p": prefix, "order": n});
        let ordered = self.peek(&t, "other:probe", q).await;
        let order_value =
            ordered.as_array().and_then(|a| a.iter().find(|r| r["path"] == sub.as_str())).map(|r| r["order"].clone());
        vec![
            ("filter=", row_at(&filtered.json["objects"])),
            ("shape", has(&shape)),
            ("shape-at", has(&shape_at)),
            ("query predicate", row_at(&pred)),
            ("query order value", order_value.is_some_and(|o| o == v)),
        ]
    }

    /// One call that writes `n` on `sub` through the named surface; its status.
    async fn write(&self, tok: &str, op: &str, n: &str) -> StatusCode {
        let sub = self.path("sub");
        let uri = format!("/act/{sub}");
        let json_ct = "application/json";
        let r = match op {
            "put" => self.req(tok, "PUT", &uri, json_ct, json!({n: "v2"}).to_string()).await,
            "putnull" => self.req(tok, "PUT", &uri, json_ct, json!({n: null}).to_string()).await,
            "patch" => {
                let body = json!({"op": "set", "n": n, "v": "v2"}).to_string();
                self.req(tok, "PATCH", &uri, "text/plain", body).await
            }
            "set" => self.probe(tok, "sub:probe", json!({"op": "set", "n": n, "v": "v2"})).await,
            "remove" => self.probe(tok, "sub:probe", json!({"op": "remove", "n": n})).await,
            "setat" => {
                let op = json!({"op": "setAt", "p": sub, "n": n, "v": "v2"});
                self.probe(tok, "other:probe", op).await
            }
            "setatif" => {
                let op = json!({"op": "setAtIf", "p": sub, "n": n, "v": "v2", "x": "v1"});
                self.probe(tok, "other:probe", op).await
            }
            "removeat" => self.probe(tok, "other:probe", json!({"op": "removeAt", "p": sub, "n": n})).await,
            other => panic!("unknown write {other}"),
        };
        r.status
    }

    /// The stored value after `op` when it took effect.
    fn after(op: &str) -> Option<Value> {
        match op {
            "putnull" | "remove" | "removeat" => None,
            _ => Some(json!("v2")),
        }
    }
}

const WRITES: [&str; 8] = ["put", "putnull", "patch", "set", "setat", "setatif", "remove", "removeat"];

/// `set-at-if` is not admitted under `atomic-invocation`.
fn writes(atomic: bool) -> Vec<&'static str> {
    WRITES.into_iter().filter(|op| !(atomic && *op == "setatif")).collect()
}

fn no_mismatches(mismatches: Vec<String>) {
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

// ---- save order -------------------------------------------------------------------------------------------

async fn every_save_order_gives_the_same_access() {
    let mut bad = Vec::new();
    for arr in Arr::ALL {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let (r, w) = (name("r"), name("w"));
            let names: Vec<String> = CALLERS.iter().map(|c| format!("{w}_{}", short(c))).collect();
            let mut seeded = vec![(r.clone(), "v1")];
            seeded.extend(names.iter().map(|n| (n.clone(), "v1")));
            fx.seed(&fx.path("sub"), &seeded);
            let mut wide = vec![rule(&r, &ADMIT_WIDE, &OWNER)];
            let mut spec = vec![rule(&r, &ADMIT_SPEC, &OWNER)];
            wide.extend(names.iter().map(|n| rule(n, &PUBLIC, &ADMIT_WIDE)));
            spec.extend(names.iter().map(|n| rule(n, &PUBLIC, &ADMIT_SPEC)));
            fx.pair(arr, wide, spec).await;
            for (c, n) in CALLERS.iter().zip(&names) {
                let got = fx.get(c, &format!("/act/{}", fx.path("sub"))).await;
                let read = got.json.get(&r).is_some();
                if read != (*c == BOTH) {
                    bad.push(format!("[{}/{arr:?}] {c} reads: {read}", fx.ctx));
                }
                fx.write(&token(c), "put", n).await;
                let wrote = fx.stored(&fx.path("sub"), n) == Some(json!("v2"));
                if wrote != (*c == BOTH) {
                    bad.push(format!("[{}/{arr:?}] {c} writes: {wrote}", fx.ctx));
                }
            }
        }
    }
    no_mismatches(bad);
}

// ---- reads ------------------------------------------------------------------------------------------------

async fn a_value_is_read_only_by_a_caller_every_read_list_admits() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let n = name("r");
            fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
            fx.pair(arr, vec![rule(&n, &ADMIT_WIDE, &OWNER)], vec![rule(&n, &ADMIT_SPEC, &OWNER)]).await;
            for c in CALLERS {
                let want = c == BOTH;
                for (surface, v) in fx.read_value(c, &n).await {
                    if (v == "v1") != want {
                        bad.push(format!("[{}/{arr:?}] {surface} by {c}: {v}", fx.ctx));
                    }
                }
                for (surface, seen) in fx.read_presence(c, &n, "v1").await {
                    if seen != want {
                        bad.push(format!("[{}/{arr:?}] {surface} by {c}: {seen}", fx.ctx));
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

/// A value one list hides must not decide where its row comes in an ordered query.
async fn a_hidden_value_does_not_move_its_row_in_an_ordered_query() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let n = name("r");
            // A second object with a value to order against, under the same pair of lists.
            fx.data_object("mid").await;
            fx.seed(&fx.path("mid"), &[(n.clone(), "m")]);
            let (so, mid) = (arr.owners().1, fx.path("mid:ref"));
            fx.deploy(so, &mid).await;
            let (wide, spec) = (vec![rule(&n, &ADMIT_WIDE, &OWNER)], vec![rule(&n, &ADMIT_SPEC, &OWNER)]);
            // The higher owner saves last.
            if arr.wide_first() {
                fx.pair(arr, wide, spec.clone()).await;
                fx.declare(so, &mid, spec).await;
            } else {
                fx.declare(so, &mid, spec.clone()).await;
                fx.pair(arr, wide, spec).await;
            }
            for c in [WIDE, SPEC, NONE, BOTH] {
                let mut orders = Vec::new();
                for v in ["a", "z"] {
                    fx.seed(&fx.path("sub"), &[(n.clone(), v)]);
                    let q = json!({"op": "query", "p": format!("{}/", fx.ns), "order": n});
                    let rows = fx.peek(&token(c), "other:probe", q).await;
                    let paths: Vec<Value> = rows.as_array().expect("rows").iter().map(|r| r["path"].clone()).collect();
                    orders.push(paths);
                }
                // `c-both` is the control: the value does order the rows for a caller who may read it.
                if (orders[0] != orders[1]) != (c == BOTH) {
                    bad.push(format!("[{}/{arr:?}] {c}: {:?} then {:?}", fx.ctx, orders[0], orders[1]));
                }
            }
        }
    }
    no_mismatches(bad);
}

async fn an_inherited_value_and_a_default_need_every_read_list_too() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let (held, dflt) = (name("held"), name("dflt"));
            fx.seed(&fx.ns, &[(held.clone(), "from-holder")]);
            fx.seed(&fx.path("sub"), &[(name("own"), "x")]);
            let decls = |read: &[&str]| {
                [&held, &dflt]
                    .map(|n| {
                        let d = with(rule(n, read, &OWNER), "inherit", json!(true));
                        with(d, "default", json!("declared"))
                    })
                    .to_vec()
            };
            fx.pair(arr, decls(&ADMIT_WIDE), decls(&ADMIT_SPEC)).await;
            for c in CALLERS {
                for (n, v) in [(&held, "from-holder"), (&dflt, "declared")] {
                    let want = if c == BOTH { json!(v) } else { Value::Null };
                    let mut got = fx.read_value(c, n).await;
                    got.extend(fx.declaring_get(c, n).await);
                    for (surface, got) in got {
                        if got != want {
                            bad.push(format!("[{}/{arr:?}] {v} through {surface} by {c}: {got}", fx.ctx));
                        }
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_read_cases() {
    crate::tests::test_support::run_async_cases!(
        every_save_order_gives_the_same_access,
        a_value_is_read_only_by_a_caller_every_read_list_admits,
        a_hidden_value_does_not_move_its_row_in_an_ordered_query,
        an_inherited_value_and_a_default_need_every_read_list_too,
    );
}

// ---- writes -----------------------------------------------------------------------------------------------

async fn every_write_surface_needs_every_write_list() {
    let mut bad = Vec::new();
    for (arr, atomic) in [(Arr::HigherWide, false), (Arr::HigherSpec, false), (Arr::HigherWide, true)] {
        for fx in fixtures(atomic) {
            fx.tree().await;
            fx.probes().await;
            let base = name("w");
            let cells: Vec<(&str, &str, String)> = writes(atomic)
                .into_iter()
                .flat_map(|op| [WIDE, SPEC, BOTH].map(|c| (op, c, format!("{base}_{op}_{}", short(c)))))
                .collect();
            let seeded: Vec<(String, &str)> = cells.iter().map(|c| (c.2.clone(), "v1")).collect();
            fx.seed(&fx.path("sub"), &seeded);
            let wide = cells.iter().map(|c| rule(&c.2, &PUBLIC, &ADMIT_WIDE)).collect();
            let spec = cells.iter().map(|c| rule(&c.2, &PUBLIC, &ADMIT_SPEC)).collect();
            fx.pair(arr, wide, spec).await;
            for (op, c, n) in &cells {
                let status = fx.write(&token(c), op, n).await;
                let got = fx.stored(&fx.path("sub"), n);
                let want = if *c == BOTH { Fx::after(op) } else { Some(json!("v1")) };
                if got != want {
                    bad.push(format!("[{}/{arr:?}] {op} by {c}: stored {got:?}, want {want:?}", fx.ctx));
                }
                if matches!(*op, "put" | "putnull") && *c != BOTH && status != StatusCode::FORBIDDEN {
                    bad.push(format!("[{}/{arr:?}] {op} by {c}: answered {status}", fx.ctx));
                }
            }
            // Control: these callers may write a name nobody declares, so a refusal above is the declarations'.
            for c in [WIDE, SPEC] {
                let free = name("free");
                let status = fx.write(&token(c), "put", &free).await;
                if !status.is_success() || fx.stored(&fx.path("sub"), &free) != Some(json!("v2")) {
                    bad.push(format!("[{}/{arr:?}] undeclared name by {c}: {status}", fx.ctx));
                }
            }
        }
    }
    no_mismatches(bad);
}

async fn final_on_either_declaration_makes_the_property_write_once() {
    let mut bad = Vec::new();
    for (arr, atomic) in [(Arr::HigherWide, false), (Arr::HigherSpec, false), (Arr::HigherSpec, true)] {
        for wide_is_final in [true, false] {
            for fx in fixtures(atomic) {
                fx.tree().await;
                fx.probes().await;
                let base = name("f");
                let cells: Vec<(&str, String)> =
                    writes(atomic).into_iter().map(|op| (op, format!("{base}_{op}"))).collect();
                let unset = format!("{base}_unset");
                let seeded: Vec<(String, &str)> = cells.iter().map(|c| (c.1.clone(), "v1")).collect();
                fx.seed(&fx.path("sub"), &seeded);
                let decls = |is_final: bool| {
                    cells
                        .iter()
                        .map(|c| c.1.as_str())
                        .chain([unset.as_str()])
                        .map(|n| with(rule(n, &PUBLIC, &PUBLIC), "final", json!(is_final)))
                        .collect::<Vec<_>>()
                };
                fx.pair(arr, decls(wide_is_final), decls(!wide_is_final)).await;
                let which = if wide_is_final { "wide" } else { "specific" };
                for (op, n) in &cells {
                    let status = fx.write(&token(BOTH), op, n).await;
                    let got = fx.stored(&fx.path("sub"), n);
                    if got != Some(json!("v1")) {
                        bad.push(format!("[{}/{arr:?}] final on the {which} one, {op}: stored {got:?}", fx.ctx));
                    }
                    if matches!(*op, "put" | "putnull") && status != StatusCode::CONFLICT {
                        bad.push(format!("[{}/{arr:?}] final on the {which} one, {op}: answered {status}", fx.ctx));
                    }
                }
                fx.write(&token(BOTH), "set", &unset).await;
                let got = fx.stored(&fx.path("sub"), &unset);
                if got != Some(json!("v2")) {
                    bad.push(format!("[{}/{arr:?}] the first write of a final property: {got:?}", fx.ctx));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// A caller one read list leaves out has no value to compare with, so no `set-at-if` of theirs swaps.
async fn set_at_if_compares_nothing_for_a_caller_one_read_list_leaves_out() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            // (caller, inherited, the expected value it names; empty for "absent").
            let mut cells: Vec<(&str, bool, &str)> = Vec::new();
            for (inherited, current) in [(false, "v1"), (true, "from-holder")] {
                for c in [WIDE, SPEC] {
                    cells.extend([(c, inherited, ""), (c, inherited, current)]);
                }
                cells.push((BOTH, inherited, current));
            }
            // An inherited name is not stored on the object: it is read from its holder.
            let own = name("r");
            let names: Vec<String> = (0..cells.len()).map(|i| format!("{own}_{i}")).collect();
            let at_holder: Vec<(String, &str)> =
                cells.iter().zip(&names).filter(|(c, _)| c.1).map(|(_, n)| (n.clone(), "from-holder")).collect();
            let at_object: Vec<(String, &str)> =
                cells.iter().zip(&names).filter(|(c, _)| !c.1).map(|(_, n)| (n.clone(), "v1")).collect();
            fx.seed(&fx.ns, &at_holder);
            fx.seed(&fx.path("sub"), &at_object);
            let decls = |read: &[&str]| {
                cells
                    .iter()
                    .zip(&names)
                    .map(|(c, n)| with(rule(n, read, &PUBLIC), "inherit", json!(c.1)))
                    .collect::<Vec<_>>()
            };
            fx.pair(arr, decls(&ADMIT_WIDE), decls(&ADMIT_SPEC)).await;
            for ((c, inherited, guess), n) in cells.iter().zip(&names) {
                let x = if guess.is_empty() { Value::Null } else { json!(guess) };
                let before = fx.stored(&fx.path("sub"), n);
                let op = json!({"op": "setAtIf", "p": fx.path("sub"), "n": n, "v": "v2", "x": x});
                let r = fx.probe(&token(c), "other:probe", op).await;
                let got = fx.stored(&fx.path("sub"), n);
                let want = if *c == BOTH { Some(json!("v2")) } else { before };
                if got != want {
                    bad.push(format!(
                        "[{}/{arr:?}] inherited={inherited}, expected {x} by {c}: stored {got:?} ({})",
                        fx.ctx, r.status
                    ));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// `final` holds against the call's own earlier write too.
async fn final_on_either_declaration_holds_within_one_call() {
    let mut bad = Vec::new();
    for (arr, atomic) in [(Arr::HigherWide, false), (Arr::HigherWide, true), (Arr::HigherSpec, true)] {
        for wide_is_final in [true, false] {
            for fx in fixtures(atomic) {
                fx.tree().await;
                fx.probes().await;
                let base = name("tw");
                let ops = [("setSet", "sub:probe"), ("setRemove", "sub:probe"), ("atAt", "other:probe")];
                let ops = ops.into_iter().chain([("atRemoveAt", "other:probe")]).collect::<Vec<_>>();
                let decls = |is_final: bool| {
                    ops.iter()
                        .map(|(op, _)| with(rule(&format!("{base}_{op}"), &PUBLIC, &PUBLIC), "final", json!(is_final)))
                        .collect::<Vec<_>>()
                };
                fx.pair(arr, decls(wide_is_final), decls(!wide_is_final)).await;
                fx.seed(&fx.path("sub"), &[(name("own"), "x")]);
                let which = if wide_is_final { "wide" } else { "specific" };
                for (op, route) in &ops {
                    let n = format!("{base}_{op}");
                    let r = fx.probe(&token(BOTH), route, json!({"op": op, "p": fx.path("sub"), "n": n})).await;
                    let got = fx.stored(&fx.path("sub"), &n);
                    if r.status == StatusCode::OK || got == Some(json!("b")) {
                        bad.push(format!(
                            "[{}/{arr:?}] final on the {which} one, {op}: {} stored {got:?}",
                            fx.ctx, r.status
                        ));
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

/// Each list's `prop:` resolves against the ancestor that holds the inherited value, not the object.
async fn prop_subjects_of_an_inherited_value_resolve_against_its_holder() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let (same, split) = (name("same"), name("split"));
            let (a1, b1, a2, b2) = (name("a"), name("b"), name("a"), name("b"));
            fx.seed(
                &fx.ns,
                &[
                    (a1.clone(), BOTH),
                    (b1.clone(), BOTH),
                    (a2.clone(), WIDE),
                    (b2.clone(), SPEC),
                    (same.clone(), "v1"),
                    (split.clone(), "v1"),
                ],
            );
            fx.seed(&fx.path("sub"), &[&a1, &b1, &a2, &b2].map(|n| (n.clone(), NONE)));
            let prop = |n: &str, attr: &str| {
                let p = format!("prop:{attr}");
                with(rule(n, &[&p], &OWNER), "inherit", json!(true))
            };
            fx.pair(arr, vec![prop(&same, &a1), prop(&split, &a2)], vec![prop(&same, &b1), prop(&split, &b2)]).await;
            for c in CALLERS {
                for (n, admitted) in [(&same, c == BOTH), (&split, false)] {
                    let want = if admitted { json!("v1") } else { Value::Null };
                    let mut got = fx.read_value(c, n).await;
                    got.extend(fx.declaring_get(c, n).await);
                    for (surface, v) in got {
                        if v != want {
                            bad.push(format!("[{}/{arr:?}] {surface} of {n} by {c}: {v}, want {want}", fx.ctx));
                        }
                    }
                    // An ordered query orders by stored values, so it says nothing about an inherited one.
                    let presence = fx.read_presence(c, n, "v1").await;
                    for (surface, seen) in presence.into_iter().filter(|p| p.0 != "query order value") {
                        if seen != admitted {
                            bad.push(format!("[{}/{arr:?}] {surface} of {n} by {c}: {seen}", fx.ctx));
                        }
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

/// A declaration with no `acl` has the write list `[owner]`.
async fn an_unstated_write_list_counts_as_the_owner() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for bare_is_wide in [true, false] {
            for fx in fixtures(false) {
                fx.tree().await;
                fx.probes().await;
                let editor = json!({"roles": ["editor"]});
                let callers = [
                    ("owner without the role", token(OWN), false),
                    ("editor who is not the owner", token_with("c-ed", editor.clone()), false),
                    ("owner with the role", token_with(OWN, editor.clone()), true),
                ];
                let base = name("w");
                let cells: Vec<(&str, usize, String)> = ["put", "set"]
                    .into_iter()
                    .flat_map(|op| (0..3).map(|i| (op, i, format!("{base}_{op}{i}"))).collect::<Vec<_>>())
                    .collect();
                let seeded: Vec<(String, &str)> = cells.iter().map(|c| (c.2.clone(), "v1")).collect();
                fx.seed(&fx.path("sub"), &seeded);
                let bare: Vec<Value> = cells.iter().map(|c| json!({"name": c.2})).collect();
                let by_role: Vec<Value> = cells.iter().map(|c| rule(&c.2, &PUBLIC, &["role:editor"])).collect();
                let (wide, spec) = if bare_is_wide { (bare, by_role) } else { (by_role, bare) };
                fx.pair(arr, wide, spec).await;
                for (op, i, n) in &cells {
                    let (who, tok, want) = &callers[*i];
                    fx.write(tok, op, n).await;
                    let wrote = fx.stored(&fx.path("sub"), n) == Some(json!("v2"));
                    if wrote != *want {
                        bad.push(format!(
                            "[{}/{arr:?}] bare rule wide={bare_is_wide}, {op} by the {who}: wrote={wrote}",
                            fx.ctx
                        ));
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

/// `prop:` reads the object's own attribute, in each list.
async fn prop_subjects_of_each_list_resolve_against_the_objects_attributes() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let (same, split) = (name("same"), name("split"));
            let (a1, b1, a2, b2) = (name("a"), name("b"), name("a"), name("b"));
            fx.seed(
                &fx.path("sub"),
                &[
                    (a1.clone(), BOTH),
                    (b1.clone(), BOTH),
                    (a2.clone(), WIDE),
                    (b2.clone(), SPEC),
                    (same.clone(), "v1"),
                    (split.clone(), "v1"),
                ],
            );
            let prop = |n: &str, attr: &str| {
                let p = format!("prop:{attr}");
                rule(n, &[&p], &[&p])
            };
            fx.pair(arr, vec![prop(&same, &a1), prop(&split, &a2)], vec![prop(&same, &b1), prop(&split, &b2)]).await;
            for c in [WIDE, SPEC, BOTH] {
                let got = fx.get(c, &format!("/act/{}", fx.path("sub"))).await;
                for (n, want) in [(&same, c == BOTH), (&split, false)] {
                    if got.json.get(n).is_some() != want {
                        bad.push(format!("[{}/{arr:?}] read of {n} by {c}: wanted {want}", fx.ctx));
                    }
                }
                for (n, want) in [(&split, false), (&same, c == BOTH)] {
                    fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
                    fx.write(&token(c), "set", n).await;
                    if (fx.stored(&fx.path("sub"), n) == Some(json!("v2"))) != want {
                        bad.push(format!("[{}/{arr:?}] write of {n} by {c}: wanted {want}", fx.ctx));
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_write_cases() {
    crate::tests::test_support::run_async_cases!(
        every_write_surface_needs_every_write_list,
        final_on_either_declaration_makes_the_property_write_once,
        final_on_either_declaration_holds_within_one_call,
        set_at_if_compares_nothing_for_a_caller_one_read_list_leaves_out,
        an_unstated_write_list_counts_as_the_owner,
        prop_subjects_of_each_list_resolve_against_the_objects_attributes,
        prop_subjects_of_an_inherited_value_resolve_against_its_holder,
    );
}

// ---- instance and shared ----------------------------------------------------------------------------------

/// One instance and one shared declaration, the higher owner saving second. Returns the shared one's
/// verb and the storage key of its values.
async fn mixed_pair(fx: &Fx, arr: Arr, instance: Vec<Value>, shared: Vec<Value>) -> (&'static str, String) {
    let instance_is_wide = matches!(arr, Arr::HigherWide);
    let (wide, spec) = if instance_is_wide { (instance, shared) } else { (shared, instance) };
    fx.pair(arr, wide, spec).await;
    if instance_is_wide {
        ("sub:spec", format!("@shared/{}", fx.path("sub")))
    } else {
        ("sub:wide", format!("@shared/{}", fx.path("{id}")))
    }
}

async fn an_instance_rule_beats_a_shared_one_for_reads_and_writes() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let n = name("s");
            let (verb, key) =
                mixed_pair(&fx, arr, vec![rule(&n, &PUBLIC, &PUBLIC)], vec![shared(&n, &PUBLIC, &PUBLIC)]).await;
            fx.seed(&key, &[(n.clone(), "shared-value")]);
            fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
            for (surface, v) in fx.read_value(BOTH, &n).await {
                if v != "v1" {
                    bad.push(format!("[{}/{arr:?}] {surface} serves {v}, not the instance value", fx.ctx));
                }
            }
            fx.probe(&token(BOTH), verb, json!({"op": "set", "n": n, "v": "v2"})).await;
            let (inst, sh) = (fx.stored(&fx.path("sub"), &n), fx.stored(&key, &n));
            if inst != Some(json!("v2")) || sh != Some(json!("shared-value")) {
                bad.push(format!("[{}/{arr:?}] set through {verb}: instance {inst:?}, shared {sh:?}", fx.ctx));
            }
        }
    }
    no_mismatches(bad);
}

/// Under an instance rule, `owner` in the shared declaration's lists is the object's owner.
async fn owner_in_a_shared_list_means_the_objects_owner_under_an_instance_rule() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let base = name("s");
            let callers = [OWN, LO, HI, BOTH];
            let names: Vec<String> = callers.iter().map(|c| format!("{base}_{}", short(c))).collect();
            let inst = names.iter().map(|n| rule(n, &PUBLIC, &PUBLIC)).collect();
            let sh = names.iter().map(|n| shared(n, &OWNER, &OWNER)).collect();
            let (verb, _) = mixed_pair(&fx, arr, inst, sh).await;
            let seeded: Vec<(String, &str)> = names.iter().map(|n| (n.clone(), "v1")).collect();
            fx.seed(&fx.path("sub"), &seeded);
            for (c, n) in callers.iter().zip(&names) {
                let want = *c == OWN;
                for (surface, v) in fx.read_value(c, n).await {
                    if (v == "v1") != want {
                        bad.push(format!("[{}/{arr:?}] {surface} by {c}: {v}", fx.ctx));
                    }
                }
                fx.probe(&token(c), verb, json!({"op": "set", "n": n, "v": "v2"})).await;
                let wrote = fx.stored(&fx.path("sub"), n) == Some(json!("v2"));
                if wrote != want {
                    bad.push(format!("[{}/{arr:?}] set by {c}: wrote={wrote}", fx.ctx));
                }
            }
        }
    }
    no_mismatches(bad);
}

async fn a_shared_rules_default_never_applies_when_an_instance_rule_matches() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let (given, none) = (name("given"), name("none"));
            let inherit = with(rule(&given, &PUBLIC, &OWNER), "inherit", json!(true));
            let inst = vec![with(inherit, "default", json!("instance-default")), rule(&none, &PUBLIC, &OWNER)];
            let sh =
                [&given, &none].map(|n| with(shared(n, &PUBLIC, &OWNER), "default", json!("shared-default"))).to_vec();
            mixed_pair(&fx, arr, inst, sh).await;
            fx.seed(&fx.path("sub"), &[(name("own"), "x")]);
            for (n, want) in [(&given, json!("instance-default")), (&none, Value::Null)] {
                for (surface, v) in fx.read_value(BOTH, n).await {
                    if v != want {
                        bad.push(format!("[{}/{arr:?}] {surface} of {n}: {v}, want {want}", fx.ctx));
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

/// The scope is `instance`, and `final` on the shared declaration still counts, judged against the object's
/// own stored value.
async fn a_shared_rules_final_counts_under_an_instance_rule() {
    let mut bad = Vec::new();
    for (arr, atomic) in [(Arr::HigherWide, false), (Arr::HigherSpec, false), (Arr::HigherSpec, true)] {
        for fx in fixtures(atomic) {
            fx.tree().await;
            fx.probes().await;
            let base = name("sf");
            let mut names: Vec<String> = writes(atomic).iter().map(|op| format!("{base}_{op}")).collect();
            // One with nothing stored on the shared declaration, one for the data plane's refusal.
            names.push(format!("{base}_bare"));
            names.push(format!("{base}_code"));
            let inst = names.iter().map(|n| rule(n, &PUBLIC, &PUBLIC)).collect();
            let sh = names.iter().map(|n| with(shared(n, &PUBLIC, &PUBLIC), "final", json!(true))).collect();
            let (_, key) = mixed_pair(&fx, arr, inst, sh).await;
            let held: Vec<(String, &str)> =
                names.iter().filter(|n| !n.ends_with("_bare")).map(|n| (n.clone(), "shared-value")).collect();
            fx.seed(&key, &held);
            let sub = fx.path("sub");
            for n in &names {
                fx.probe(&token(BOTH), "sub:probe", json!({"op": "set", "n": n, "v": "v1"})).await;
                let got = fx.stored(&sub, n);
                if got != Some(json!("v1")) {
                    bad.push(format!("[{}/{arr:?}] first write of {n}: instance {got:?}", fx.ctx));
                }
            }
            // The second writes start from a stored instance value whatever the first ones did.
            let seeded: Vec<(String, &str)> = names.iter().map(|n| (n.clone(), "v1")).collect();
            fx.seed(&sub, &seeded);
            for op in writes(atomic).into_iter().chain(["bare"]) {
                let n = format!("{base}_{op}");
                fx.write(&token(BOTH), if op == "bare" { "set" } else { op }, &n).await;
                let got = fx.stored(&sub, &n);
                if got != Some(json!("v1")) {
                    bad.push(format!("[{}/{arr:?}] second write, {op}: instance {got:?}", fx.ctx));
                }
            }
            let n = format!("{base}_code");
            let r = fx.put_json(BOTH, &format!("/act/{sub}"), json!({ n.as_str(): "v2" })).await;
            if r.status != StatusCode::CONFLICT || r.json["restact_code"] != "property-final" {
                bad.push(format!("[{}/{arr:?}] second PUT answers {} {}", fx.ctx, r.status, r.json["restact_code"]));
            }
        }
    }
    no_mismatches(bad);
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_instance_over_shared_cases() {
    crate::tests::test_support::run_async_cases!(
        an_instance_rule_beats_a_shared_one_for_reads_and_writes,
        owner_in_a_shared_list_means_the_objects_owner_under_an_instance_rule,
        a_shared_rules_default_never_applies_when_an_instance_rule_matches,
        a_shared_rules_final_counts_under_an_instance_rule,
    );
}

// ---- three declarations, natives, redeploy ----------------------------------------------------------------

async fn three_declarations_apply_together() {
    const FOUR: [&str; 4] = ["c-all", "c-12", "c-13", "c-23"];
    let mut bad = Vec::new();
    for fx in fixtures(false) {
        fx.tree().await;
        fx.data_object("mid").await;
        let leaf = "mid/leaf";
        fx.object(OWN, &fx.path(leaf), &FOUR).await;
        fx.deploy(HI, &fx.path("{a}/{b}:probe")).await;
        let n = name("t");
        // One name per writer, and one per place of the only `final`.
        let written = FOUR.map(|c| format!("{n}_{}", short(c)));
        let finals = [0, 1, 2].map(|i| format!("{n}_final{i}"));
        fx.seed(&fx.path(leaf), &[(n.clone(), "v1")]);
        let seeded: Vec<(String, &str)> = written.iter().chain(&finals).map(|n| (n.clone(), "v1")).collect();
        fx.seed(&fx.path(leaf), &seeded);
        // Each caller but `c-all` is left out by exactly one list.
        let routes = [
            (fx.path("{a}/{b}:one"), ["sub:c-all", "sub:c-12", "sub:c-13"]),
            (fx.path("{a}/leaf:two"), ["sub:c-all", "sub:c-12", "sub:c-23"]),
            (fx.path("mid/leaf:three"), ["sub:c-all", "sub:c-13", "sub:c-23"]),
        ];
        for (i, (route, list)) in routes.iter().enumerate() {
            fx.deploy(HI, route).await;
            let mut decls = vec![rule(&n, list, &OWNER)];
            decls.extend(written.iter().map(|w| rule(w, &PUBLIC, list)));
            decls.extend(
                finals.iter().enumerate().map(|(j, f)| with(rule(f, &PUBLIC, &PUBLIC), "final", json!(i == j))),
            );
            fx.declare(HI, route, decls).await;
        }
        for c in FOUR {
            let got = fx.get(c, &format!("/act/{}", fx.path(leaf))).await;
            if got.status != StatusCode::OK || got.json.get(&n).is_some() != (c == "c-all") {
                bad.push(format!("[{}] {c} reads: {}", fx.ctx, got.text));
            }
        }
        for (c, w) in FOUR.iter().zip(&written) {
            fx.probe(&token(c), "mid/leaf:probe", json!({"op": "set", "n": w, "v": "v2"})).await;
            let want = if *c == "c-all" { "v2" } else { "v1" };
            if fx.stored(&fx.path(leaf), w) != Some(json!(want)) {
                bad.push(format!("[{}] set by {c}: want {want}", fx.ctx));
            }
        }
        for (i, f) in finals.iter().enumerate() {
            fx.probe(&token("c-all"), "mid/leaf:probe", json!({"op": "set", "n": f, "v": "v2"})).await;
            if fx.stored(&fx.path(leaf), f) != Some(json!("v1")) {
                bad.push(format!("[{}] final on {} alone was not applied", fx.ctx, routes[i].0));
            }
        }
    }
    no_mismatches(bad);
}

async fn a_natives_declaration_adds_up_with_an_uploaded_one() {
    let mut bad = Vec::new();
    let n = name("nat");
    let declare_native = |exec: &WasmtimeExecutor, ns: &str, n: &str| {
        let mut spec = NativeVerbSpec::new(VerbKind::Function, crate::policy::Policy::default_for("anonymous"));
        let list = || ADMIT_WIDE.iter().map(|s| crate::policy::Subject::Sub(s[4..].to_string())).collect();
        spec.data_properties = vec![crate::policy::PropertyDef {
            name: n.to_string(),
            scope: crate::policy::PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: crate::policy::PropAcl { read: list(), write: list() },
        }];
        exec.register_native_verb(&format!("{ns}/{{id}}:nat"), spec, Arc::new(|_| Ok(Vec::new())));
    };
    // The upload on a narrower pattern than the native's, then on the native's own. The save check refuses the
    // second once the native is there, so there the native is registered after the upload is stored.
    for (route, native_last) in [("sub:up", false), ("{id}:up", true)] {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            if !native_last {
                declare_native(&fx.exec, &fx.ns, &n);
            }
            fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
            let up = fx.path(route);
            fx.deploy(HI, &up).await;
            fx.declare(HI, &up, vec![rule(&n, &ADMIT_SPEC, &ADMIT_SPEC)]).await;
            if native_last {
                declare_native(&fx.exec, &fx.ns, &n);
            }
            for c in CALLERS {
                let got = fx.get(c, &format!("/act/{}", fx.path("sub"))).await;
                if got.status != StatusCode::OK || got.json.get(&n).is_some() != (c == BOTH) {
                    bad.push(format!("[{}] {route}: {c} reads: {}", fx.ctx, got.text));
                }
            }
            for c in [WIDE, SPEC, BOTH] {
                fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
                fx.write(&token(c), "set", &n).await;
                if (fx.stored(&fx.path("sub"), &n) == Some(json!("v2"))) != (c == BOTH) {
                    bad.push(format!("[{}] {route}: set by {c}", fx.ctx));
                }
            }
        }
    }
    no_mismatches(bad);
}

async fn redeploying_a_declaring_verb_keeps_the_rules_added_up() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let n = name("r");
            fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
            fx.pair(arr, vec![rule(&n, &ADMIT_WIDE, &OWNER)], vec![rule(&n, &ADMIT_SPEC, &OWNER)]).await;
            let (wo, so) = arr.owners();
            fx.deploy(wo, &fx.path("{id}:wide")).await;
            fx.deploy(so, &fx.path("sub:spec")).await;
            for c in CALLERS {
                let got = fx.get(c, &format!("/act/{}", fx.path("sub"))).await;
                if got.json.get(&n).is_some() != (c == BOTH) {
                    bad.push(format!("[{}/{arr:?}] {c} reads: {}", fx.ctx, got.text));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// Two shared declarations of different owners, which only natives or older records can hold: every list
/// applies, each list's `owner` is its own verb's owner, and the value lives on the most specific path.
async fn two_shared_declarations_keep_each_lists_owner() {
    use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
    let mut bad = Vec::new();
    let (x, y, z, w) = (name("x"), name("y"), name("z"), name("w"));
    let names = (x.clone(), y.clone(), z.clone(), w.clone());
    let register: Register = Box::new(move |exec, ns| {
        // Each owner is admitted to `x` by name in the other's list only.
        for (route, owner, other) in [("{id}:na", HI, LO), ("sub:nb", LO, HI)] {
            let mut spec = NativeVerbSpec::new(VerbKind::Function, crate::policy::Policy::default_for(owner));
            let of_x = vec![Subject::Owner, Subject::Sub(other.to_string())];
            let open = vec![Subject::Public];
            spec.data_properties = [
                (&names.0, of_x, false),
                (&names.1, vec![Subject::Owner], false),
                (&names.2, open.clone(), route == "sub:nb"),
                (&names.3, open, route == "{id}:na"),
            ]
            .into_iter()
            .map(|(n, list, final_)| PropertyDef {
                name: n.clone(),
                scope: PropScope::Shared,
                final_,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: PropAcl { read: list.clone(), write: list },
            })
            .collect();
            exec.register_native_verb(&format!("{ns}/{route}"), spec, Arc::new(|_| Ok(Vec::new())));
        }
    });
    for fx in fixtures_with(false, &register) {
        fx.tree().await;
        fx.probes().await;
        // Write-once in one of the two only, the more specific or the wider; `sub:probe` declares neither.
        for n in [&z, &w] {
            fx.seed(&format!("@shared/{}", fx.path("sub")), &[(n.clone(), "v1")]);
            let r = fx.probe(&token(BOTH), "sub:probe", json!({"op": "set", "n": n, "v": "v2"})).await;
            let got = fx.stored(&format!("@shared/{}", fx.path("sub")), n);
            if r.status != StatusCode::CONFLICT || got != Some(json!("v1")) {
                bad.push(format!("[{}] set of write-once {n}: {} {}, stored {got:?}", fx.ctx, r.status, r.text));
            }
        }
        // A verb of another definition, bound to `sub`: its `get` reads the shared value from the store.
        fx.deploy(HI, &fx.path("{id}:outside")).await;
        let (key, wide_key) = (format!("@shared/{}", fx.path("sub")), format!("@shared/{}", fx.path("{id}")));
        fx.seed(&key, &[(x.clone(), "v1"), (y.clone(), "v1")]);
        fx.seed(&wide_key, &[(x.clone(), "wide-value"), (y.clone(), "wide-value")]);
        for c in [HI, LO, OWN, BOTH] {
            for (n, admitted) in [(&x, c == HI || c == LO), (&y, false)] {
                let want = if admitted { json!("v1") } else { Value::Null };
                let get = fx.peek(&token(c), "sub:outside", json!({"op": "get", "n": n})).await;
                let op = json!({"op": "getAt", "p": fx.path("sub"), "n": n});
                let at = fx.peek(&token(c), "other:probe", op).await;
                for (surface, v) in [("get", get), ("get-at", at)] {
                    if v != want {
                        bad.push(format!("[{}] {surface} of {n} by {c}: {v}, want {want}", fx.ctx));
                    }
                }
                fx.probe(&token(c), "sub:probe", json!({"op": "set", "n": n, "v": "v2"})).await;
                let got = fx.stored(&key, n);
                if got != Some(json!(if admitted { "v2" } else { "v1" })) {
                    bad.push(format!("[{}] set of {n} by {c}: stored {got:?}", fx.ctx));
                }
                fx.seed(&key, &[(n.clone(), "v1")]);
            }
        }
    }
    no_mismatches(bad);
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_many_declaration_cases() {
    crate::tests::test_support::run_async_cases!(
        three_declarations_apply_together,
        a_natives_declaration_adds_up_with_an_uploaded_one,
        redeploying_a_declaring_verb_keeps_the_rules_added_up,
        two_shared_declarations_keep_each_lists_owner,
    );
}

// ---- a wide instance rule beside a specific shared one, on a path no verb is anchored at ------------------

/// `ns/{a}/{b}:wide` declares `instance`, `ns/{a}/leaf:spec` declares `shared`, `ns/{a}/{b}:probe` calls;
/// `ns/mid/leaf` is stored and `ns/other/leaf` is not.
async fn leaf_pair(fx: &Fx, instance: Vec<Value>, sh: Vec<Value>) {
    fx.tree().await;
    fx.data_object("mid").await;
    fx.data_object("mid/leaf").await;
    let (w, s) = (fx.path("{a}/{b}:wide"), fx.path("{a}/leaf:spec"));
    fx.deploy(HI, &w).await;
    fx.deploy(LO, &s).await;
    fx.deploy(HI, &fx.path("{a}/{b}:probe")).await;
    fx.declare(LO, &s, sh).await;
    fx.declare(HI, &w, instance).await;
}

fn both_public(n: &str) -> (Vec<Value>, Vec<Value>) {
    (vec![rule(n, &PUBLIC, &PUBLIC)], vec![shared(n, &PUBLIC, &PUBLIC)])
}

// Each case runs a control first: the same call on a name only the instance rule declares.

/// The control's name beside `n`'s two declarations.
fn with_control(n: &str, ctl: &str) -> (Vec<Value>, Vec<Value>) {
    let (mut inst, sh) = both_public(n);
    inst.push(rule(ctl, &PUBLIC, &PUBLIC));
    (inst, sh)
}

/// The name is the object's own, so deleting the object closes it for the rest of the call.
async fn a_delete_closes_the_member() {
    for fx in fixtures(false) {
        let (n, ctl) = (name("d"), name("ctl"));
        let (inst, sh) = with_control(&n, &ctl);
        leaf_pair(&fx, inst, sh).await;
        for m in [&ctl, &n] {
            let op = json!({"op": "deleteSet", "n": m, "v": "v2"});
            let r = fx.probe(&token(OWN), "mid/leaf:probe", op).await;
            let shared_value = fx.stored(&format!("@shared/{}", fx.path("{a}/leaf")), m);
            assert!(
                r.status == StatusCode::CONFLICT && shared_value.is_none(),
                "[{}] set of {m} after delete: {} {}, shared {shared_value:?}",
                fx.ctx,
                r.status,
                r.text
            );
        }
    }
}

async fn a_removal_on_an_absent_object_finds_nothing() {
    for fx in fixtures(false) {
        let (n, ctl) = (name("rm"), name("ctl"));
        let (inst, sh) = with_control(&n, &ctl);
        leaf_pair(&fx, inst, sh).await;
        for m in [&ctl, &n] {
            let r = fx.probe(&token(BOTH), "other/leaf:spec", json!({"op": "remove", "n": m})).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{}] remove of {m}: {}", fx.ctx, r.text);
        }
    }
}

/// The write lands on the object, so a write scope of that object admits it.
async fn a_write_scope_of_the_object_admits_the_write() {
    for fx in fixtures(false) {
        let (n, ctl) = (name("ws"), name("ctl"));
        let (inst, sh) = with_control(&n, &ctl);
        leaf_pair(&fx, inst, sh).await;
        let leaf = fx.path("mid/leaf");
        for m in [&ctl, &n] {
            for (scope, want) in [(fx.path("other"), None), (leaf.clone(), Some(json!("v2")))] {
                let req = Request::builder()
                    .method("POST")
                    .uri(format!("/act/{leaf}:probe"))
                    .header(header::HOST, "localhost")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token(BOTH)))
                    .header("restact-write-scope", format!("\"{scope}\""))
                    .body(Body::from(json!({"op": "set", "n": m, "v": "v2"}).to_string()))
                    .expect("request");
                let status = crate::grants::test_router(&fx.st).oneshot(req).await.expect("response").status();
                assert_eq!(fx.stored(&leaf, m), want, "[{}] {m} under scope {scope}: {status}", fx.ctx);
            }
        }
    }
}

/// A call that creates the object reads an inherited member through `get-at` of its own path as `get` does.
async fn get_at_of_a_created_object_reads_as_get_does() {
    for fx in fixtures(false) {
        let (n, ctl) = (name("in"), name("ctl"));
        let inst = [&n, &ctl].map(|m| with(rule(m, &PUBLIC, &PUBLIC), "inherit", json!(true))).to_vec();
        leaf_pair(&fx, inst, vec![shared(&n, &PUBLIC, &PUBLIC)]).await;
        fx.seed(&fx.ns, &[(n.clone(), "from-holder"), (ctl.clone(), "from-holder")]);
        // Each call creates the object, so it is removed between the two.
        for m in [&ctl, &n] {
            let op = json!({"op": "createAt", "o": name("own"), "n": m});
            let got = fx.peek(&token(OWN), "other/leaf:probe", op).await;
            assert_eq!(got, json!({"get": "from-holder", "at": "from-holder"}), "[{}] {m}", fx.ctx);
            let uri = format!("/act/{}", fx.path("other/leaf"));
            let r = fx.req(&token(OWN), "DELETE", &uri, "text/plain", String::new()).await;
            assert!(r.status.is_success(), "[{}] removing the created object: {}", fx.ctx, r.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_bound_frame_cases() {
    crate::tests::test_support::run_async_cases!(
        a_delete_closes_the_member,
        a_removal_on_an_absent_object_finds_nothing,
        a_write_scope_of_the_object_admits_the_write,
        get_at_of_a_created_object_reads_as_get_does,
    );
}

// ---- a rule that changes between the call and the commit --------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum MidCall {
    /// The one declaration is narrowed. Guard: the commit sees a change made during the call.
    Narrowed,
    /// The higher owner adds a declaration that leaves the writer out.
    SecondExcludes,
    /// The higher owner adds a declaration that admits the writer.
    SecondAdmits,
    /// The same, and it says `final` for a property that already has a value.
    SecondFinal,
    /// The one declaration is removed, and none applies any more.
    Removed,
}

async fn a_commit_checks_the_rules_in_force_then(atomic: bool) {
    let mut bad = Vec::new();
    for change in
        [MidCall::Narrowed, MidCall::SecondExcludes, MidCall::SecondAdmits, MidCall::SecondFinal, MidCall::Removed]
    {
        let (reached_tx, reached_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let gate = Arc::new((Mutex::new(reached_tx), Mutex::new(release_rx)));
        let n = name("c");
        let set = n.clone();
        let register: Register = Box::new(move |exec, ns| {
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
            spec.granted_data = true;
            spec.limits.wall_clock_ms = 60_000;
            let (gate, set) = (gate.clone(), set.clone());
            exec.register_native_verb(
                &format!("{ns}/sub:hold"),
                spec,
                Arc::new(move |ctx: &mut NativeCtx| {
                    ctx.set(&set, "v2")?;
                    gate.0.lock().expect("gate").send(()).expect("the test waits");
                    let _ = gate.1.lock().expect("gate").recv_timeout(Duration::from_secs(30));
                    Ok(Vec::new())
                }),
            );
        });
        for fx in fixtures_with(atomic, &register) {
            fx.tree().await;
            fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
            let (w, s) = (fx.path("{id}:wide"), fx.path("sub:spec"));
            fx.deploy(HI, &w).await;
            fx.deploy(LO, &s).await;
            fx.declare(LO, &s, vec![rule(&n, &PUBLIC, &ADMIT_SPEC)]).await;
            let (st, uri) = (fx.st.clone(), format!("/act/{}", fx.path("sub:hold")));
            let call = tokio::spawn(async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::HOST, "localhost")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token(BOTH)))
                    .body(Body::empty())
                    .expect("request");
                crate::grants::test_router(&st).oneshot(req).await.expect("response").status()
            });
            tokio::task::block_in_place(|| reached_rx.recv_timeout(Duration::from_secs(30)))
                .expect("the verb never reached its hold (the intercept did not fire)");
            let change_rules = async {
                match change {
                    MidCall::Narrowed => fx.declare(LO, &s, vec![rule(&n, &PUBLIC, &OWNER)]).await,
                    MidCall::Removed => fx.declare(LO, &s, Vec::new()).await,
                    MidCall::SecondExcludes => fx.declare(HI, &w, vec![rule(&n, &PUBLIC, &ADMIT_WIDE[..1])]).await,
                    MidCall::SecondAdmits => fx.declare(HI, &w, vec![rule(&n, &PUBLIC, &ADMIT_WIDE)]).await,
                    MidCall::SecondFinal => {
                        let d = with(rule(&n, &PUBLIC, &ADMIT_WIDE), "final", json!(true));
                        fx.declare(HI, &w, vec![d]).await
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(20), change_rules).await.expect("the save waits on the call");
            release_tx.send(()).expect("the verb waits");
            let status = call.await.expect("call");
            let wrote = fx.stored(&fx.path("sub"), &n) == Some(json!("v2"));
            let want = match change {
                MidCall::Narrowed | MidCall::SecondExcludes => StatusCode::FORBIDDEN,
                MidCall::SecondFinal => StatusCode::CONFLICT,
                MidCall::SecondAdmits => StatusCode::OK,
                MidCall::Removed => StatusCode::SERVICE_UNAVAILABLE,
            };
            if wrote != matches!(change, MidCall::SecondAdmits) || status != want {
                bad.push(format!("[{}] {change:?}: wrote={wrote} ({status})", fx.ctx));
            }
        }
    }
    no_mismatches(bad);
}

async fn at_the_default_level() {
    a_commit_checks_the_rules_in_force_then(false).await;
}

async fn under_atomic_invocation() {
    a_commit_checks_the_rules_in_force_then(true).await;
}

/// A native verb that holds its writes open until the test has changed a declaration.
struct Held {
    register: Register,
    reached: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

/// `sub:hold` sets `kept`, sets or removes `n`, then waits. `kept` shows whether the frame's other writes were stored.
fn held(n: &str, remove: bool) -> Held {
    let (reached_tx, reached) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let gate = Arc::new((Mutex::new(reached_tx), Mutex::new(release_rx)));
    let n = n.to_string();
    let register: Register = Box::new(move |exec, ns| {
        let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
        spec.granted_data = true;
        spec.limits.wall_clock_ms = 60_000;
        let (gate, n) = (gate.clone(), n.clone());
        exec.register_native_verb(
            &format!("{ns}/sub:hold"),
            spec,
            Arc::new(move |ctx: &mut NativeCtx| {
                ctx.set("kept", "v2")?;
                if remove {
                    ctx.remove(&n)?;
                } else {
                    ctx.set(&n, "v2")?;
                }
                gate.0.lock().expect("gate").send(()).expect("the test waits");
                let _ = gate.1.lock().expect("gate").recv_timeout(Duration::from_secs(30));
                Ok(Vec::new())
            }),
        );
    });
    Held { register, reached, release }
}

/// What the commit must answer once `after` has replaced `before`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    Forbidden,
    Final,
    /// The rule read at commit admits the write but keeps the value in the other record.
    SendAgain,
    Stored,
}

struct Swap {
    label: &'static str,
    before: fn(&str) -> Value,
    after: fn(&str) -> Value,
    /// What the object and the shared record hold before the call.
    seeds: (Option<&'static str>, Option<&'static str>),
    remove: bool,
    then: Then,
}

fn once(d: Value) -> Value {
    with(d, "final", json!(true))
}

fn swaps() -> Vec<Swap> {
    let swap = |label, before, after, seeds, then| Swap { label, before, after, seeds, remove: false, then };
    let mine: fn(&str) -> Value = |n| rule(n, &PUBLIC, &ADMIT_SPEC);
    let mine_shut: fn(&str) -> Value = |n| rule(n, &PUBLIC, &OWNER);
    let mine_once: fn(&str) -> Value = |n| once(rule(n, &PUBLIC, &ADMIT_SPEC));
    let ours: fn(&str) -> Value = |n| shared(n, &PUBLIC, &ADMIT_SPEC);
    let ours_shut: fn(&str) -> Value = |n| shared(n, &PUBLIC, &OWNER);
    let ours_once: fn(&str) -> Value = |n| once(shared(n, &PUBLIC, &ADMIT_SPEC));
    let mut all = vec![
        swap("instance to shared, writer left out", mine, ours_shut, (Some("v1"), None), Then::Forbidden),
        swap("instance to shared, write-once and set", mine, ours_once, (None, Some("v1")), Then::Final),
        swap("instance to shared, admitted", mine, ours, (None, None), Then::SendAgain),
        swap("shared to instance, writer left out", ours, mine_shut, (None, Some("v1")), Then::Forbidden),
        swap("shared to instance, write-once and set", ours, mine_once, (Some("v1"), None), Then::Final),
        swap("shared to instance, admitted", ours, mine, (None, None), Then::SendAgain),
        swap("shared, writer left out", ours, ours_shut, (None, Some("v1")), Then::Forbidden),
        swap("shared, turned write-once and set", ours, ours_once, (None, Some("v1")), Then::Final),
        // Guard: a declaration saved again without a change refuses nothing.
        swap("shared, unchanged", ours, ours, (None, Some("v1")), Then::Stored),
    ];
    all.push(Swap {
        remove: true,
        ..swap("removal, shared, writer left out", ours, ours_shut, (None, Some("v1")), Then::Forbidden)
    });
    all.push(Swap {
        remove: true,
        ..swap("removal, instance to shared", mine, ours, (Some("v1"), None), Then::SendAgain)
    });
    all
}

/// The commit judges by the whole rule it reads, scope and lists included.
async fn a_commit_judges_by_the_whole_rule_it_reads(atomic: bool) {
    let mut bad = Vec::new();
    for swap in swaps() {
        let n = name("s");
        let hold = held(&n, swap.remove);
        for fx in fixtures_with(atomic, &hold.register) {
            fx.tree().await;
            let (sub, spec) = (fx.path("sub"), fx.path("sub:spec"));
            let record = format!("@shared/{sub}");
            for (key, v) in [(&sub, swap.seeds.0), (&record, swap.seeds.1)] {
                if let Some(v) = v {
                    fx.seed(key, &[(n.clone(), v)]);
                }
            }
            fx.deploy(LO, &spec).await;
            fx.declare(LO, &spec, vec![(swap.before)(&n)]).await;
            let (st, uri) = (fx.st.clone(), format!("/act/{}", fx.path("sub:hold")));
            let call = tokio::spawn(async move {
                let req = Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::HOST, "localhost")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token(BOTH)))
                    .body(Body::empty())
                    .expect("request");
                let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
                let retry = resp.headers().get(header::RETRY_AFTER).map(|v| v.to_str().expect("ascii").to_string());
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                (status, retry, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
            });
            tokio::task::block_in_place(|| hold.reached.recv_timeout(Duration::from_secs(30)))
                .expect("the verb never reached its hold (the intercept did not fire)");
            tokio::time::timeout(Duration::from_secs(20), fx.declare(LO, &spec, vec![(swap.after)(&n)]))
                .await
                .expect("the save waits on the call");
            hold.release.send(()).expect("the verb waits");
            let (status, retry, body) = call.await.expect("call");
            let code = body["restact_code"].as_str().unwrap_or_default();
            let answered = match swap.then {
                Then::Forbidden => status == StatusCode::FORBIDDEN && code == "forbidden",
                Then::Final => status == StatusCode::CONFLICT && code == "property-final",
                Then::SendAgain => {
                    status == StatusCode::SERVICE_UNAVAILABLE && code == "unavailable" && retry.as_deref() == Some("1")
                }
                Then::Stored => status.is_success(),
            };
            let kept = fx.stored(&sub, "kept").is_some();
            let now = (fx.stored(&sub, &n), fx.stored(&record, &n));
            let want = if swap.then == Then::Stored {
                (None, Some(json!("v2")))
            } else {
                (swap.seeds.0.map(Value::from), swap.seeds.1.map(Value::from))
            };
            if !answered || now != want || kept != (swap.then == Then::Stored) {
                bad.push(format!(
                    "[{}] {}: want {:?}, got {status} {code} retry={retry:?} kept={kept} object={:?} shared={:?}",
                    fx.ctx, swap.label, swap.then, now.0, now.1
                ));
            }
        }
    }
    no_mismatches(bad);
}

async fn the_whole_rule_at_the_default_level() {
    a_commit_judges_by_the_whole_rule_it_reads(false).await;
}

async fn the_whole_rule_under_atomic_invocation() {
    a_commit_judges_by_the_whole_rule_it_reads(true).await;
}

/// `sub:hold` by `BOTH`, running beside the test.
fn call_hold(fx: &Fx) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let (st, uri) = (fx.st.clone(), format!("/act/{}", fx.path("sub:hold")));
    tokio::spawn(async move {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {}", token(BOTH)))
            .body(Body::empty())
            .expect("request");
        let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
    })
}

/// A frame that meets a `shared` rule only after it started works on the stored shared value, as the next call does.
async fn a_rule_that_turns_shared_mid_call_reads_the_shared_record(atomic: bool) {
    let mut bad = Vec::new();
    for (once_only, remove) in [(false, false), (false, true), (true, false), (true, true)] {
        let n = name("t");
        let (reached_tx, reached) = mpsc::channel::<()>();
        let (release, release_rx) = mpsc::channel::<()>();
        let gate = Arc::new((Mutex::new(reached_tx), Mutex::new(release_rx)));
        let at_the_write = Arc::new(Mutex::new(None));
        let register: Register = Box::new({
            let (n, at_the_write) = (n.clone(), at_the_write.clone());
            move |exec, ns| {
                let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
                spec.granted_data = true;
                spec.limits.wall_clock_ms = 60_000;
                let (gate, n, at_the_write) = (gate.clone(), n.clone(), at_the_write.clone());
                exec.register_native_verb(
                    &format!("{ns}/sub:hold"),
                    spec,
                    Arc::new(move |ctx: &mut NativeCtx| {
                        let before = ctx.get(&n)?;
                        gate.0.lock().expect("gate").send(()).expect("the test waits");
                        let _ = gate.1.lock().expect("gate").recv_timeout(Duration::from_secs(30));
                        // A write-once name is written before any read: the write itself must meet the stored value.
                        let found = if once_only { None } else { Some(ctx.get(&n)?) };
                        let wrote = if remove { ctx.remove(&n) } else { ctx.set(&n, "v2") };
                        let wrote = wrote.map_err(|e| e.code).err();
                        *at_the_write.lock().expect("code") = wrote.clone();
                        let after = ctx.get(&n)?;
                        let seen = json!({"before": before, "found": found, "wrote": wrote, "after": after});
                        Ok(serde_json::to_vec(&seen).expect("json"))
                    }),
                );
            }
        });
        let all = fixtures_with(atomic, &register);
        assert!(!all.is_empty(), "no fixture ran: build the JS runner");
        for fx in all {
            fx.tree().await;
            let (sub, spec) = (fx.path("sub"), fx.path("sub:spec"));
            let record = format!("@shared/{sub}");
            fx.seed(&sub, &[(n.clone(), "own")]);
            fx.seed(&record, &[(n.clone(), "v1")]);
            fx.deploy(LO, &spec).await;
            fx.declare(LO, &spec, vec![rule(&n, &PUBLIC, &ADMIT_SPEC)]).await;
            let call = call_hold(&fx);
            tokio::task::block_in_place(|| reached.recv_timeout(Duration::from_secs(30)))
                .expect("the verb never reached its hold (the intercept did not fire)");
            let turned = shared(&n, &PUBLIC, &ADMIT_SPEC);
            let turned = if once_only { once(turned) } else { turned };
            tokio::time::timeout(Duration::from_secs(20), fx.declare(LO, &spec, vec![turned]))
                .await
                .expect("the save waits on the call");
            release.send(()).expect("the verb waits");
            let (status, body) = call.await.expect("call");
            let left = fx.stored(&record, &n);
            let ok = if once_only {
                // The refusal ends the call, so its own reads are not in the answer.
                let refused = at_the_write.lock().expect("code").take();
                refused.as_deref() == Some("property-final")
                    && status == StatusCode::CONFLICT
                    && body["restact_code"] == "property-final"
                    && left == Some(json!("v1"))
            } else {
                let now = (!remove).then(|| json!("v2"));
                let want = json!({"before": "own", "found": "v1", "wrote": null, "after": now});
                status.is_success() && body == want && left == now
            };
            if !ok || fx.stored(&sub, &n) != Some(json!("own")) {
                bad.push(format!(
                    "[{}] once={once_only} remove={remove}: {status} {body}, shared record {left:?}",
                    fx.ctx
                ));
            }
        }
    }
    no_mismatches(bad);
}

/// A shared record that cannot be read when the frame first needs it fails the call: it is never "no value", and a
/// write is not decided without it.
async fn a_failed_late_read_fails_the_call() {
    use crate::tests::fault_store_tests::FaultStore;
    for op in ["get", "set", "remove"] {
        let n = name("f");
        let (reached_tx, reached) = mpsc::channel::<()>();
        let (release, release_rx) = mpsc::channel::<()>();
        let gate = Arc::new((Mutex::new(reached_tx), Mutex::new(release_rx)));
        let register: Register = Box::new({
            let n = n.clone();
            move |exec, ns| {
                let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("anonymous"));
                spec.granted_data = true;
                spec.limits.wall_clock_ms = 60_000;
                let (gate, n) = (gate.clone(), n.clone());
                exec.register_native_verb(
                    &format!("{ns}/sub:hold"),
                    spec,
                    Arc::new(move |ctx: &mut NativeCtx| {
                        gate.0.lock().expect("gate").send(()).expect("the test waits");
                        let _ = gate.1.lock().expect("gate").recv_timeout(Duration::from_secs(30));
                        match op {
                            "get" => ctx.get(&n).map(|_| ())?,
                            "set" => ctx.set(&n, "v2")?,
                            _ => ctx.remove(&n)?,
                        }
                        Ok(Vec::new())
                    }),
                );
            }
        });
        let mut mem = backends();
        mem.truncate(1);
        let faults = FaultStore::new(mem[0].store.clone());
        mem[0].store = faults.clone();
        let mut all = fixtures_on(mem, false, &register);
        let fx = all.pop().expect("no fixture ran: build the JS runner");
        fx.tree().await;
        let (sub, spec) = (fx.path("sub"), fx.path("sub:spec"));
        let record = format!("@shared/{sub}");
        fx.seed(&sub, &[(n.clone(), "own")]);
        fx.seed(&record, &[(n.clone(), "v1")]);
        fx.deploy(LO, &spec).await;
        fx.declare(LO, &spec, vec![rule(&n, &PUBLIC, &ADMIT_SPEC)]).await;
        let call = call_hold(&fx);
        tokio::task::block_in_place(|| reached.recv_timeout(Duration::from_secs(30)))
            .expect("the verb never reached its hold (the intercept did not fire)");
        fx.declare(LO, &spec, vec![shared(&n, &PUBLIC, &ADMIT_SPEC)]).await;
        // One fault only, so the commit's own read of the record would succeed.
        faults.fail_get_attrs_nth(&record, 1);
        release.send(()).expect("the verb waits");
        let (status, body) = call.await.expect("call");
        assert_eq!(faults.injected(), 1, "{op}: the late read must meet the fault");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{op}: {body}");
        assert_eq!(body["restact_code"], "unavailable", "{op}");
        assert_eq!(fx.stored(&record, &n), Some(json!("v1")), "{op}");
    }
}

async fn a_turn_to_shared_at_the_default_level() {
    a_rule_that_turns_shared_mid_call_reads_the_shared_record(false).await;
}

async fn a_turn_to_shared_under_atomic_invocation() {
    a_rule_that_turns_shared_mid_call_reads_the_shared_record(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_mid_call_cases() {
    crate::tests::test_support::run_async_cases!(
        a_turn_to_shared_at_the_default_level,
        a_turn_to_shared_under_atomic_invocation,
        a_failed_late_read_fails_the_call,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_commit_cases() {
    crate::tests::test_support::run_async_cases!(
        at_the_default_level,
        under_atomic_invocation,
        the_whole_rule_at_the_default_level,
        the_whole_rule_under_atomic_invocation,
    );
}

// ---- guards -----------------------------------------------------------------------------------------------

/// Guard.
async fn one_declaration_applies_alone() {
    let mut bad = Vec::new();
    for fx in fixtures(false) {
        fx.tree().await;
        fx.probes().await;
        let (n, once) = (name("r"), name("once"));
        fx.seed(&fx.path("sub"), &[(n.clone(), "v1"), (once.clone(), "v1")]);
        let s = fx.path("sub:spec");
        fx.deploy(LO, &s).await;
        let fin = with(rule(&once, &PUBLIC, &PUBLIC), "final", json!(true));
        fx.declare(LO, &s, vec![rule(&n, &ADMIT_SPEC, &ADMIT_SPEC), fin]).await;
        for c in CALLERS {
            let listed = c == SPEC || c == BOTH;
            for (surface, v) in fx.read_value(c, &n).await {
                if (v == "v1") != listed {
                    bad.push(format!("[{}] {surface} by {c}: {v}", fx.ctx));
                }
            }
        }
        for c in [WIDE, SPEC] {
            fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
            fx.write(&token(c), "set", &n).await;
            if (fx.stored(&fx.path("sub"), &n) == Some(json!("v2"))) != (c == SPEC) {
                bad.push(format!("[{}] set by {c}", fx.ctx));
            }
        }
        fx.write(&token(BOTH), "set", &once).await;
        if fx.stored(&fx.path("sub"), &once) != Some(json!("v1")) {
            bad.push(format!("[{}] final", fx.ctx));
        }
    }
    no_mismatches(bad);
}

/// Guard: resolution stops at the first level that declares the name; an undeclared name is public.
async fn declarations_at_other_depths_do_not_add_up() {
    let mut bad = Vec::new();
    for fx in fixtures(false) {
        fx.tree().await;
        fx.probes().await;
        let (both, above, plain) = (name("both"), name("above"), name("plain"));
        fx.seed(&fx.path("sub"), &[(both.clone(), "v1"), (above.clone(), "v1"), (plain.clone(), "v1")]);
        let (top, deep) = (format!("{}:top", fx.ns), fx.path("{id}:deep"));
        fx.deploy(HI, &top).await;
        fx.deploy(HI, &deep).await;
        fx.declare(HI, &top, vec![rule(&both, &ADMIT_WIDE, &OWNER), rule(&above, &ADMIT_WIDE, &OWNER)]).await;
        fx.declare(HI, &deep, vec![rule(&both, &ADMIT_SPEC, &OWNER)]).await;
        for c in CALLERS {
            let got = fx.get(c, &format!("/act/{}", fx.path("sub"))).await;
            let want = [(&both, c == SPEC || c == BOTH), (&above, c == WIDE || c == BOTH), (&plain, true)];
            for (n, w) in want {
                if got.json.get(n).is_some() != w {
                    bad.push(format!("[{}] {n} by {c}: {}", fx.ctx, got.text));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// Guard: `inherit` and `default` come from the most specific instance declaration, not from any other.
async fn inherit_and_default_come_from_the_most_specific_declaration() {
    let mut bad = Vec::new();
    for arr in Arr::TWO {
        for fx in fixtures(false) {
            fx.tree().await;
            fx.probes().await;
            let (plain, given) = (name("plain"), name("given"));
            fx.seed(&fx.ns, &[(plain.clone(), "from-holder")]);
            fx.seed(&fx.path("sub"), &[(name("own"), "x")]);
            let inherit =
                |n: &str, d: &str| with(with(rule(n, &PUBLIC, &OWNER), "inherit", json!(true)), "default", json!(d));
            let wide = vec![inherit(&plain, "wide-default"), inherit(&given, "wide-default")];
            let spec = vec![rule(&plain, &PUBLIC, &OWNER), inherit(&given, "specific-default")];
            fx.pair(arr, wide, spec).await;
            for (n, want) in [(&plain, Value::Null), (&given, json!("specific-default"))] {
                for (surface, v) in fx.read_value(BOTH, n).await {
                    if v != want {
                        bad.push(format!("[{}/{arr:?}] {surface} of {n}: {v}, want {want}", fx.ctx));
                    }
                }
            }
        }
    }
    no_mismatches(bad);
}

/// Guard: a shared rule with no instance rule beside it keeps the declaring verb's owner as `owner`.
async fn a_shared_rule_alone_keeps_its_verbs_owner() {
    for fx in fixtures(false) {
        fx.tree().await;
        fx.probes().await;
        let n = name("s");
        let s = fx.path("sub:spec");
        fx.deploy(LO, &s).await;
        fx.declare(LO, &s, vec![shared(&n, &OWNER, &OWNER)]).await;
        let key = format!("@shared/{}", fx.path("sub"));
        for (c, want) in [(LO, "v2"), (OWN, "v1")] {
            fx.seed(&key, &[(n.clone(), "v1")]);
            fx.probe(&token(c), "sub:spec", json!({"op": "set", "n": n, "v": "v2"})).await;
            assert_eq!(fx.stored(&key, &n), Some(json!(want)), "[{}] set by {c}", fx.ctx);
        }
    }
}

// ---- a verb of the pattern that does not declare the name -------------------------------------------------

/// The shared names of the table: `v` with a read and a write list, `f` write-once.
const V: &str = "v";
const F: &str = "f";

fn pattern_decls() -> Vec<Value> {
    vec![shared(V, &ADMIT_WIDE, &ADMIT_SPEC), with(shared(F, &PUBLIC, &PUBLIC), "final", json!(true))]
}

/// The tree, `ns/{id}:a` declaring both names and `ns/{id}:b` declaring nothing.
async fn same_pattern(fx: &Fx) {
    fx.tree().await;
    let a = fx.path("{id}:a");
    fx.deploy(HI, &a).await;
    fx.deploy(HI, &fx.path("{id}:b")).await;
    fx.declare(HI, &a, pattern_decls()).await;
}

fn shared_key(fx: &Fx) -> String {
    format!("@shared/{}", fx.path("{id}"))
}

impl Fx {
    /// The pattern's shared state holds `v`, and `f` when given; neither object stores either.
    fn reset(&self, f: Option<&str>) {
        let mut attrs = crate::store::Attrs::new();
        attrs.insert(V.to_string(), json!("v1"));
        if let Some(f) = f {
            attrs.insert(F.to_string(), json!(f));
        }
        self.st.store.put_attrs(&shared_key(self), &attrs).expect("seed shared");
        for leaf in ["sub", "other"] {
            let mut o = self.st.store.get_attrs(&self.path(leaf)).expect("store read");
            o.remove(V);
            o.remove(F);
            self.st.store.put_attrs(&self.path(leaf), &o).expect("seed object");
        }
    }

    /// The shared `v` and `f`, and every copy of either on an object.
    fn state(&self) -> Value {
        let key = shared_key(self);
        let mut on_objects = Vec::new();
        for leaf in ["sub", "other"] {
            for n in [V, F] {
                if let Some(v) = self.stored(&self.path(leaf), n) {
                    on_objects.push(format!("{leaf}.{n}={v}"));
                }
            }
        }
        json!({"v": self.stored(&key, V), "f": self.stored(&key, F), "objects": on_objects})
    }
}

/// One cell: who does what, what the declaring verb answers, and what is then stored.
struct Cell {
    who: &'static str,
    op: Value,
    /// `f` before the call.
    f: Option<&'static str>,
    status: u16,
    /// The probe's `v`, on a `200`.
    value: Value,
    after_v: Option<&'static str>,
    after_f: Option<&'static str>,
}

/// A call that stores nothing and answers `status`.
fn refused(who: &'static str, op: Value, status: u16) -> Cell {
    Cell { who, op, f: Some("v1"), status, value: Value::Null, after_v: Some("v1"), after_f: Some("v1") }
}

fn read_cell(who: &'static str, value: Value) -> Cell {
    Cell { value, ..refused(who, json!({"op": "get", "n": V}), 200) }
}

fn stores(who: &'static str, op: Value, after_v: Option<&'static str>) -> Cell {
    Cell { value: json!("ok"), after_v, ..refused(who, op, 200) }
}

fn cells(fx: &Fx, atomic: bool) -> Vec<Cell> {
    let (sub, other) = (fx.path("sub"), fx.path("other"));
    let set = |n: &str| json!({"op": "set", "n": n, "v": "v2"});
    let remove = |n: &str| json!({"op": "remove", "n": n});
    let set_at = |p: &str, n: &str| json!({"op": "setAt", "p": p, "n": n, "v": "v2"});
    let swap = |p: &str, n: &str, x: &str| json!({"op": "setAtIf", "p": p, "n": n, "v": "v2", "x": x});
    let mut all = vec![
        read_cell(BOTH, json!("v1")),
        read_cell(WIDE, json!("v1")),
        read_cell(SPEC, Value::Null),
        read_cell(NONE, Value::Null),
        refused(WIDE, set(V), 403),
        refused(NONE, set(V), 403),
        refused(WIDE, remove(V), 403),
        refused(NONE, remove(V), 403),
        refused(BOTH, set(F), 409),
        refused(BOTH, set_at(&sub, F), 409),
        // Shared state is never written by path, on any other object.
        refused(BOTH, set_at(&other, F), 403),
        refused(BOTH, remove(F), 409),
        Cell { f: None, after_f: Some("v2"), ..stores(BOTH, set(F), Some("v1")) },
        Cell { f: None, after_f: None, ..refused(BOTH, json!({"op": "setSet", "n": F}), 409) },
        Cell { f: None, after_f: None, ..refused(BOTH, json!({"op": "setRemove", "n": F}), 409) },
        stores(BOTH, set(V), Some("v2")),
        stores(SPEC, set(V), Some("v2")),
        Cell { value: json!("v2"), ..stores(BOTH, json!({"op": "setGet", "n": V, "v": "v2"}), Some("v2")) },
        stores(BOTH, set_at(&sub, V), Some("v2")),
        refused(BOTH, set_at(&other, V), 403),
        stores(BOTH, remove(V), None),
    ];
    if !atomic {
        all.extend([
            // A compare-and-swap writes by path, so it swaps no shared value, on the bound object either.
            refused(BOTH, swap(&sub, V, "v1"), 403),
            refused(BOTH, swap(&sub, V, "zz"), 403),
            refused(BOTH, swap(&sub, F, "v1"), 403),
            refused(BOTH, swap(&other, V, "v1"), 403),
        ]);
    }
    all
}

/// Each cell through the declaring verb, which must meet it, and through another verb of the pattern,
/// which must answer and store the same.
async fn a_verb_of_the_pattern_that_declares_nothing_uses_the_shared_state() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for fx in fixtures(atomic) {
            same_pattern(&fx).await;
            for c in cells(&fx, atomic) {
                let mut answers = Vec::new();
                for verb in ["sub:a", "sub:b"] {
                    fx.reset(c.f);
                    let r = fx.probe(&token(c.who), verb, c.op.clone()).await;
                    // An error names the verb that was called.
                    let text = r.text.replace(&format!("\":{}\"", &verb[4..]), "\":VERB\"");
                    let value = if r.status == StatusCode::OK { r.json["v"].clone() } else { Value::Null };
                    answers.push((r.status.as_u16(), value, fx.state(), text));
                }
                let want_state = json!({"v": c.after_v, "f": c.after_f, "objects": []});
                let (a, b) = (&answers[0], &answers[1]);
                let at = format!("[{}] {} {}", fx.ctx, c.who, c.op);
                if (a.0, &a.1, &a.2) != (c.status, &c.value, &want_state) {
                    bad.push(format!("{at}: declaring verb {} {} {}, {}", a.0, a.1, a.2, a.3));
                }
                if a != b {
                    bad.push(format!(
                        "{at}: other verb {} {} {} {}; declaring verb {} {} {}",
                        b.0, b.1, b.2, b.3, a.0, a.1, a.2
                    ));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// The cells whose answer the declaring verb does not fix: compared, not stated.
async fn the_other_surfaces_answer_as_for_the_declaring_verb() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for fx in fixtures(atomic) {
            same_pattern(&fx).await;
            fx.deploy(HI, &fx.path("other:probe")).await;
            let (sub, other) = (fx.path("sub"), fx.path("other"));
            let ops = [
                json!({"op": "getAt", "p": sub, "n": V}),
                json!({"op": "getAt", "p": other, "n": V}),
                json!({"op": "removeAt", "p": other, "n": V}),
                json!({"op": "removeAt", "p": other, "n": F}),
                json!({"op": "shape"}),
            ];
            for who in [BOTH, SPEC] {
                for op in &ops {
                    let mut answers = Vec::new();
                    for verb in ["sub:a", "sub:b"] {
                        fx.reset(Some("v1"));
                        let r = fx.probe(&token(who), verb, op.clone()).await;
                        let value = if r.status == StatusCode::OK { r.json["v"].clone() } else { Value::Null };
                        answers.push((r.status.as_u16(), value, fx.state()));
                    }
                    if answers[0] != answers[1] {
                        bad.push(format!(
                            "[{}] {who} {op}: other verb {:?}; declaring verb {:?}",
                            fx.ctx, answers[1], answers[0]
                        ));
                    }
                }
            }
            // The bound `get` and `get-at` from elsewhere agree.
            fx.reset(Some("v1"));
            let op = json!({"op": "getAt", "p": sub, "n": V});
            let at = fx.peek(&token(BOTH), "other:probe", op).await;
            let got = fx.probe(&token(BOTH), "sub:b", json!({"op": "get", "n": V})).await;
            if got.json["v"] != at {
                bad.push(format!("[{}] get {}, get-at from elsewhere {at}", fx.ctx, got.text));
            }
        }
    }
    no_mismatches(bad);
}

/// The same operations as the probe script, from a native handler.
fn native_probe(ctx: &mut NativeCtx) -> Result<Vec<u8>, crate::wasm_exec::InvocationError> {
    let a: Value = serde_json::from_slice(ctx.input()).expect("probe input");
    let s = |k: &str| a[k].as_str().unwrap_or_default().to_string();
    let (n, p, value) = (s("n"), s("p"), a["v"].clone());
    let out = match s("op").as_str() {
        "get" => ctx.get_value(&n)?.unwrap_or(Value::Null),
        "setGet" => {
            ctx.set_value(&n, &value)?;
            ctx.get_value(&n)?.unwrap_or(Value::Null)
        }
        op => {
            match op {
                "set" => ctx.set_value(&n, &value)?,
                "setAt" => ctx.set_value_at(&p, &n, &value)?,
                "remove" => ctx.remove(&n)?,
                "setSet" => {
                    ctx.set(&n, "a")?;
                    ctx.set(&n, "b")?;
                }
                "setRemove" => {
                    ctx.set(&n, "a")?;
                    ctx.remove(&n)?;
                }
                other => panic!("unknown native op {other}"),
            }
            json!("ok")
        }
    };
    Ok(json!({"v": out}).to_string().into_bytes())
}

async fn a_native_verb_of_the_pattern_uses_the_shared_state() {
    let mut bad = Vec::new();
    let register: Register = Box::new(|exec, ns| {
        let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for(HI));
        spec.granted_data = true;
        exec.register_native_verb(&format!("{ns}/{{id}}:natb"), spec, Arc::new(native_probe));
    });
    for atomic in [false, true] {
        for fx in fixtures_with(atomic, &register) {
            same_pattern(&fx).await;
            // Native verbs have no `set-at-if`.
            for c in cells(&fx, true) {
                fx.reset(c.f);
                let r = fx.probe(&token(c.who), "sub:natb", c.op.clone()).await;
                let value = if r.status == StatusCode::OK { r.json["v"].clone() } else { Value::Null };
                let got = (r.status.as_u16(), value, fx.state());
                let want = (c.status, c.value, json!({"v": c.after_v, "f": c.after_f, "objects": []}));
                if got != want {
                    bad.push(format!("[{}] {} {}: {got:?}, want {want:?}; {}", fx.ctx, c.who, c.op, r.text));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// `ns/{id}:onChange`, declaring nothing. It marks on `other` that it ran, then does what the object's `poke` says.
/// A refused write ends the call, which undoes the mark only under atomic invocation.
const HOOK: &str = r#"function invoke(i) {
  const e = JSON.parse(i);
  const poke = obj.get("poke");
  if (!poke || obj.getAt(e.object.replace(/sub$/, "other"), "ran") === poke) return "idle";
  obj.setAt(e.object.replace(/sub$/, "other"), "ran", poke);
  if (poke === "get") obj.set("seen", String(obj.get("v")));
  if (poke === "set") obj.set("v", "v2");
  if (poke === "final") obj.set("f", "v2");
  if (poke === "remove") obj.remove("f");
  return "ok";
}"#;

async fn a_hook_of_the_pattern_uses_the_shared_state() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for fx in fixtures(atomic) {
            same_pattern(&fx).await;
            let hook = fx.path("{id}:onChange");
            let uri = format!(
                "/act/modules?verb={hook}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000"
            );
            let r = fx.req(&token(HI), "POST", &uri, "text/javascript", HOOK.to_string()).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] setup deploy {hook}: {}", fx.ctx, r.text);
            // The hook runs as its registrant, whom `v`'s lists must admit.
            let decls = vec![shared(V, &PUBLIC, &PUBLIC), with(shared(F, &PUBLIC, &PUBLIC), "final", json!(true))];
            fx.declare(HI, &fx.path("{id}:a"), decls).await;
            let (sub, other) = (fx.path("sub"), fx.path("other"));
            for (poke, f, refused, after_v, after_f) in [
                ("get", Some("v1"), false, "v1", Some("v1")),
                ("set", Some("v1"), false, "v2", Some("v1")),
                ("final", Some("v1"), true, "v1", Some("v1")),
                ("final", None, false, "v1", Some("v2")),
                ("remove", Some("v1"), true, "v1", Some("v1")),
            ] {
                fx.reset(f);
                fx.seed(&other, &[("ran".to_string(), "not yet")]);
                let r = fx.put_json(OWN, &format!("/act/{sub}"), json!({"poke": poke})).await;
                assert!(r.status.is_success(), "[{}] poke {poke}: {}", fx.ctx, r.text);
                let ran = fx.stored(&other, "ran");
                let mark = if atomic && refused { "not yet" } else { poke };
                assert_eq!(ran, Some(json!(mark)), "[{}] the hook's mark for {poke} with f={f:?}", fx.ctx);
                let want = json!({"v": after_v, "f": after_f, "objects": []});
                if fx.state() != want {
                    bad.push(format!("[{}] hook {poke} with f={f:?}: {}, want {want}", fx.ctx, fx.state()));
                }
                if poke == "get" && fx.stored(&sub, "seen") != Some(json!("v1")) {
                    bad.push(format!("[{}] hook get saw {:?}", fx.ctx, fx.stored(&sub, "seen")));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// One call's frame loads the pattern's shared state and the values its own declarations inherit.
async fn a_verb_that_inherits_a_value_reads_the_shared_state_too() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        for fx in fixtures(atomic) {
            same_pattern(&fx).await;
            let n = name("inherited");
            fx.seed(&fx.ns, &[(n.clone(), "from-holder")]);
            let inherits = with(rule(&n, &PUBLIC, &PUBLIC), "inherit", json!(true));
            fx.declare(HI, &fx.path("{id}:b"), vec![inherits]).await;
            fx.reset(Some("v1"));
            for (m, want) in [(V, "v1"), (n.as_str(), "from-holder")] {
                let r = fx.probe(&token(BOTH), "sub:b", json!({"op": "get", "n": m})).await;
                if r.json["v"] != json!(want) {
                    bad.push(format!("[{}] get {m}: {}, want {want}", fx.ctx, r.text));
                }
            }
        }
    }
    no_mismatches(bad);
}

/// A verb with no shared rule in effect reads no `@shared/` record: with no shared declaration on the
/// pattern, and with one that an instance rule at the same level beats.
async fn a_verb_with_no_shared_rule_in_effect_reads_no_shared_record() {
    use crate::tests::fault_store_tests::FaultStore;
    let mut bad = Vec::new();
    let cases = [("no shared declaration", false), ("an instance rule beats it", true)];
    for (atomic, (case, beaten)) in [false, true].into_iter().flat_map(|a| cases.map(|c| (a, c))) {
        let mut logs = Vec::new();
        let mut wrapped = backends();
        for be in &mut wrapped {
            let log = FaultStore::new(be.store.clone());
            be.store = log.clone();
            logs.push(log);
        }
        let nothing: Register = Box::new(|_, _| {});
        for (fx, log) in fixtures_on(wrapped, atomic, &nothing).iter().zip(logs) {
            fx.tree().await;
            fx.deploy(HI, &fx.path("{id}:b")).await;
            let n = name("n");
            let own = vec![rule(&n, &PUBLIC, &PUBLIC)];
            if beaten {
                // The shared rule is the wider pattern's, the instance rule `sub`'s own.
                fx.pair(Arr::HigherSpec, vec![shared(&n, &PUBLIC, &PUBLIC)], own).await;
            } else {
                let a = fx.path("{id}:a");
                fx.deploy(HI, &a).await;
                fx.declare(HI, &a, own).await;
            }
            fx.seed(&fx.path("sub"), &[(n.clone(), "v1")]);
            let before = log.get_attrs_log().len();
            for op in ["get", "set"] {
                let r = fx.probe(&token(BOTH), "sub:b", json!({"op": op, "n": n, "v": "v2"})).await;
                assert_eq!(r.status, StatusCode::OK, "[{}] {case} {op}: {}", fx.ctx, r.text);
            }
            let read = log.get_attrs_log().split_off(before);
            assert!(read.contains(&fx.path("sub")), "[{}] {case}: the counting store saw no read", fx.ctx);
            let extra: Vec<_> = read.iter().filter(|p| p.starts_with("@shared/")).collect();
            if !extra.is_empty() {
                bad.push(format!("[{}] {case}: read {extra:?}", fx.ctx));
            }
        }
    }
    no_mismatches(bad);
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_same_pattern_cases() {
    crate::tests::test_support::run_async_cases!(
        a_verb_of_the_pattern_that_declares_nothing_uses_the_shared_state,
        the_other_surfaces_answer_as_for_the_declaring_verb,
        a_native_verb_of_the_pattern_uses_the_shared_state,
        a_hook_of_the_pattern_uses_the_shared_state,
        a_verb_that_inherits_a_value_reads_the_shared_state_too,
        a_verb_with_no_shared_rule_in_effect_reads_no_shared_record,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn added_up_guard_cases() {
    crate::tests::test_support::run_async_cases!(
        one_declaration_applies_alone,
        declarations_at_other_depths_do_not_add_up,
        inherit_and_default_come_from_the_most_specific_declaration,
        a_shared_rule_alone_keeps_its_verbs_owner,
    );
}
