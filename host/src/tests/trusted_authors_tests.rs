//! `RESTACT_TRUSTED_AUTHORS` (ADR-0227): with the setting on, a verb that could use its caller's authority runs only
//! for callers who trust its author. Child of [`super`] (`delegation_stamp_tests`), reusing its world.
//! Run with `cargo test -p restactd --lib trusted_`.
//!
//! Every cell deploys on a host without the setting and asks the same request there first, so a red run names the
//! missing rule and not a broken fixture. A second host over the same store then holds the list. Cells ending in
//! `_under_process_isolation` run the same core with a worker process, which reads the list from its environment.

use super::*;

use std::collections::{BTreeMap, BTreeSet};

use crate::http_verb::HttpVerbsConfig;
use crate::policy::ObjectBinding;
use crate::tests::grants_tests::token_with;
use crate::tests::webhook_verify_tests as hooked;

const REFUSED: &str = "a verb in this request would run with the authority of someone who did not save its code, and this server allows that only for authors its operator trusts";
const WARNED: &str = "this verb runs with its caller's authority, and this server refuses that for signed-in callers other than you; deploy it with runs_as=owner, or without object, compose, event and llm";
const WARNED_NOT_OWNER: &str = "this verb runs with its caller's authority, and this server refuses that for every signed-in caller, the verb's owner included, because its owner did not save this code; its owner must save it again";
const NEVER_FIRES: &str = "the target's code was saved neither by you nor by an author this server trusts, so this registration would never fire";
const VAR: &str = "RESTACT_TRUSTED_AUTHORS";

/// What a `:get` accessor may be there to hide.
const STORED: &str = "stored-value";

macro_rules! cells {
    ($name:ident, $isolated:ident, $core:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            for b in bk() {
                let Some(site) = Site::over(b.name, b.store.clone()) else {
                    return;
                };
                $core(&site).await;
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn $isolated() {
            let Some(site) = Site::isolated() else {
                return;
            };
            $core(&site).await;
        }
    };
}

// ---- fixture ----------------------------------------------------------------

/// One store, and the hosts opened over it.
struct Site {
    name: &'static str,
    store: Arc<dyn Store>,
    shared: Arc<dyn crate::shared_state::SharedState>,
    /// The operator who may move ownership.
    op: String,
    /// A native action every in-process host serves.
    native: String,
    /// The worker binary and the data directory of a site under process isolation.
    worker: Option<(PathBuf, tempfile::TempDir)>,
}

impl Site {
    fn make(name: &'static str, store: Arc<dyn Store>, worker: Option<(PathBuf, tempfile::TempDir)>) -> Site {
        Site {
            name,
            store,
            shared: Arc::new(crate::shared_state::InProcessSharedState::new()),
            op: uniq("taop"),
            native: format!("{}:run", uniq("tanat")),
            worker,
        }
    }

    fn over(name: &'static str, store: Arc<dyn Store>) -> Option<Site> {
        have_runner().then(|| Site::make(name, store, None))
    }

    fn isolated() -> Option<Site> {
        if !have_runner() {
            return None;
        }
        let Some(host) = host_binary() else {
            if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
            }
            eprintln!("  (skip) restactd binary not built");
            return None;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
        Some(Site::make("isolated", store, Some((host, dir))))
    }

    /// A host without authentication: what it deploys has no named author.
    fn open(&self) -> W {
        let exec = WasmtimeExecutor::new(self.store.clone()).expect("executor");
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        W::from(finish(st, &self.store), self.store.clone(), None)
    }

    /// A host with sign-in whose `RESTACT_TRUSTED_AUTHORS` is `list`.
    fn host(&self, list: Option<&str>) -> W {
        self.host_with(list, list, ObjectBinding::Implicit)
    }

    /// As [`Self::host`], with the worker's value of the variable and the binding mode stated.
    fn host_with(&self, list: Option<&str>, worker_list: Option<&str>, binding: ObjectBinding) -> W {
        let mut exec = WasmtimeExecutor::new(self.store.clone()).expect("executor");
        exec.set_trusted_authors(list.and_then(|v| {
            crate::policy::parse_trusted_authors(Some(v.as_ref()), true).expect("a list a server accepts")
        }));
        let exec: Arc<dyn crate::executors::Executor> = match &self.worker {
            None => {
                self.add_native(&exec);
                Arc::new(exec)
            }
            Some((host, dir)) => {
                let data = dir.path().to_str().expect("utf8").to_string();
                let mut pe = crate::process_exec::ProcessExecutor::new(exec, Some(data)).expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(host.clone());
                if let Some(v) = worker_list {
                    pe.set_worker_var(VAR, v.to_string());
                }
                Arc::new(pe)
            }
        };
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        let st = crate::tests::http_tests::with_reown_policy(st, &[format!("sub:{}", self.op).as_str()]);
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.mcp_enabled = true;
        st.http_verbs = Some(HttpVerbsConfig::for_test(&["x-a"], &[], false));
        st.shared = self.shared.clone();
        st.object_binding = binding;
        let st = finish(Arc::new(st), &self.store);
        crate::discovery::refresh_advertised_features(&st);
        W::from(st, self.store.clone(), None)
    }

    fn add_native(&self, exec: &WasmtimeExecutor) {
        let handler: crate::wasm_exec::NativeHandler =
            Arc::new(|_: &mut crate::wasm_exec::NativeCtx| Ok(b"ran-native".to_vec()));
        let policy = crate::policy::Policy {
            owner: "the-host".into(),
            read: vec![crate::policy::Subject::Public],
            execute: vec![crate::policy::Subject::Public],
            write: vec![crate::policy::Subject::Owner],
        };
        let mut spec = crate::wasm_exec::NativeVerbSpec::new(crate::wasm_exec::VerbKind::Action, policy);
        spec.granted_data = true;
        exec.register_native_verb(&self.native, spec, handler);
    }
}

#[derive(Clone)]
struct Person {
    sub: String,
    tok: String,
}

fn person(prefix: &str) -> Person {
    let sub = uniq(prefix);
    let tok = token_with(&sub, json!({"exp": now_unix() + 3600}));
    Person { sub, tok }
}

/// A request with any headers, body and media type.
async fn send(w: &W, m: &str, uri: &str, tok: Option<&str>, extra: &[(&str, &str)], ct: &str, body: &str) -> Resp {
    let mut rq =
        Request::builder().method(m).uri(uri).header(header::HOST, "localhost").header(header::CONTENT_TYPE, ct);
    if let Some(t) = tok {
        rq = rq.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in extra {
        rq = rq.header(*k, *v);
    }
    let rq = rq.body(Body::from(body.to_string())).expect("request");
    let resp = crate::grants::test_router(&w.st).oneshot(rq).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

async fn run(w: &W, tok: Option<&str>, route: &str) -> Resp {
    w.req("POST", &format!("/act/{route}"), tok, Some(json!({}))).await
}

/// One tool call on the `/mcp` facet.
async fn mcp(w: &W, tok: Option<&str>, tool: &str, args: Value) -> Resp {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    let extra = [("accept", "application/json, text/event-stream"), ("mcp-protocol-version", "2025-11-25")];
    send(w, "POST", "/mcp", tok, &extra, "application/json", &body.to_string()).await
}

/// An object everybody may read, write and delete, so only the rule under test decides whether a verb runs.
async fn shared_obj(w: &W, owner: &Person, name: &str) {
    let everybody = json!({"read": ["public"], "write": ["public"], "delete": ["public"]});
    let body = json!({"kept": STORED, "$policy": everybody});
    let r = w.req("PUT", &format!("/act/{name}"), Some(&owner.tok), Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup {name}: {}", r.text);
}

fn fn_src(label: &str) -> String {
    format!(r#"function invoke(i){{ return "{label}"; }}"#)
}

/// Counts its runs in `n` on its own bound object.
fn counted(label: &str) -> String {
    format!(r#"function invoke(i){{ obj.set("n",String(Number(obj.get("n")||"0")+1)); return "{label}"; }}"#)
}

fn pass_src(route: &str) -> String {
    format!(r#"function invoke(i){{ return compose("{route}",""); }}"#)
}

async fn share_write(w: &W, owner: Option<&str>, route: &str, sub: &str) {
    let uri = format!("/act/{route}/policy");
    let g = w.req("GET", &uri, owner, None).await;
    assert_eq!(g.status, StatusCode::OK, "policy {route}: {}", g.text);
    let mut pol = g.json.clone();
    pol["write"] = json!(["owner", format!("sub:{sub}")]);
    let r = w.req("PUT", &uri, owner, Some(pol)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "share {route}: {}", r.text);
}

async fn save(w: &W, tok: &str, route: &str, src: &str) {
    // Never the bytes already stored, so this is a code write whatever the store does with equal content.
    let src = format!("{src}\n// saved again");
    let r = w.src("PUT", &format!("/act/{route}/code"), tok, &src).await;
    assert!(r.status.is_success(), "save {route}: {} {}", r.status, r.text);
}

/// Why `r` is not the refusal of ADR-0227 D5, or nothing.
fn not_refused(r: &Resp) -> Option<String> {
    let fixed = r.status == StatusCode::FORBIDDEN
        && r.json["restact_code"] == "forbidden"
        && r.json["detail"] == REFUSED
        && !r.headers.contains_key("retry-after");
    let leaks = r.text.contains("ran-") || r.text.contains(STORED);
    (!fixed || leaks).then(|| format!("want the fixed 403, got {} {}", r.status, r.text))
}

fn not_ran(r: &Resp, label: &str) -> Option<String> {
    (!r.status.is_success() || !r.text.contains(label)).then(|| format!("want {label}, got {} {}", r.status, r.text))
}

/// Every finding of a cell, so one red run shows the whole table.
#[derive(Default)]
struct Findings(Vec<String>);

impl Findings {
    fn note(&mut self, what: &str, found: Option<String>) {
        if let Some(f) = found {
            self.0.push(format!("{what}: {f}"));
        }
    }

    fn check(&mut self, what: &str, holds: bool) {
        self.note(what, (!holds).then(|| "does not hold".to_string()));
    }

    fn report(self, site: &Site) {
        assert!(self.0.is_empty(), "[{}] {} findings:\n{}", site.name, self.0.len(), self.0.join("\n"));
    }
}

// ---- the rule table ------------------------------------------------------------

/// The people and the verbs of the table. A verb `x` answers `ran-x`.
struct Cast {
    people: BTreeMap<&'static str, Person>,
    routes: BTreeMap<&'static str, String>,
    /// The verbs that count their runs on their own object.
    counting: BTreeSet<&'static str>,
}

/// Verbs of the unlisted author that differ only in what they were granted.
const GRANTS: [(&str, &str); 6] = [
    ("no-grant", "compose=deny&object=deny&event=deny&llm=deny"),
    ("object-only", "compose=deny&object=allow&event=deny&llm=deny"),
    ("compose-only", "compose=allow&object=deny&event=deny&llm=deny"),
    ("event-only", "compose=deny&object=deny&event=allow&llm=deny"),
    ("llm-only", "compose=deny&object=deny&event=deny&llm=deny"),
    ("as-owner", "runs_as=owner"),
];

impl Cast {
    fn who(&self, name: &str) -> &Person {
        &self.people[name]
    }

    fn tok(&self, name: &str) -> Option<&str> {
        (name != "visitor").then(|| self.people[name].tok.as_str())
    }

    fn route(&self, name: &str) -> &str {
        &self.routes[name]
    }

    /// `list` with `@name` replaced by that person's subject.
    fn list(&self, list: &str) -> String {
        self.people.iter().fold(list.to_string(), |l, (n, p)| l.replace(&format!("@{n}"), &format!("sub:{}", p.sub)))
    }

    async fn runs(&self, w: &W, verb: &str) -> u64 {
        let object = self.route(verb).split(':').next().expect("object").to_string();
        w.num(&self.who("user").tok, &object, "n").await
    }
}

async fn cast(site: &Site) -> Cast {
    let people: BTreeMap<&'static str, Person> =
        ["publisher", "stranger", "grantee", "user"].into_iter().map(|n| (n, person(n))).collect();
    let (publisher, stranger, grantee) = (&people["publisher"], &people["stranger"], &people["grantee"]);
    let mut routes = BTreeMap::new();
    let mut counting = BTreeSet::new();

    let open = site.open();
    for name in ["seeded", "seeded-replaced"] {
        let route = format!("{}:run", uniq("taseed"));
        let uri = format!("/act/modules?verb={route}&lang=text/javascript&wall_ms=30000&kind=action&exec=public");
        let r = send(&open, "POST", &uri, None, &[], "text/javascript", &fn_src(&format!("ran-{name}"))).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup {name}: {}", r.text);
        routes.insert(name, route);
    }
    share_write(&open, None, &routes["seeded-replaced"], &grantee.sub).await;

    let w = site.host(None);
    save(&w, &grantee.tok, &routes["seeded-replaced"], &fn_src("ran-seeded-replaced")).await;
    for (name, owner) in [
        ("listed", publisher),
        ("unlisted", stranger),
        ("listed-by-grantee", publisher),
        ("listed-by-agent", publisher),
        ("unlisted-by-listed", stranger),
        ("unlisted-by-agent", stranger),
        ("moved-to-listed", stranger),
    ] {
        let object = uniq("ta");
        let route = format!("{object}:run");
        shared_obj(&w, owner, &object).await;
        w.must_deploy(&owner.tok, &route, "kind=action&exec=public", &counted(&format!("ran-{name}"))).await;
        counting.insert(name);
        routes.insert(name, route);
    }
    for (name, extra) in GRANTS {
        let route = format!("{}:run", uniq("tag"));
        let extra = format!("kind=action&exec=public&{extra}");
        w.must_deploy(&stranger.tok, &route, &extra, &fn_src(&format!("ran-{name}"))).await;
        routes.insert(name, route);
    }
    // No fixture host offers a model connector, which `llm=allow` needs, so the stored grant is written directly.
    grant_llm(&w, &routes["llm-only"]);

    for (name, owner, writer) in
        [("listed-by-grantee", publisher, grantee), ("unlisted-by-listed", stranger, publisher)]
    {
        share_write(&w, Some(&owner.tok), &routes[name], &writer.sub).await;
        save(&w, &writer.tok, &routes[name], &counted(&format!("ran-{name}"))).await;
    }
    for (name, owner) in [("listed-by-agent", publisher), ("unlisted-by-agent", stranger)] {
        let (_id, delegated) = w.grant(&owner.tok, &grantee.sub, false).await;
        save(&w, &delegated, &routes[name], &counted(&format!("ran-{name}"))).await;
    }
    let path = routes["moved-to-listed"].split(':').next().expect("object").to_string();
    let op = token_with(&site.op, json!({"exp": now_unix() + 3600}));
    let body = json!({"from": stranger.sub, "to": publisher.sub, "path": path});
    let r = w.req("POST", "/admin/reown", Some(&op), Some(body)).await;
    assert_eq!(r.status, StatusCode::OK, "setup reown: {}", r.text);
    if site.worker.is_none() {
        routes.insert("native", site.native.clone());
    }
    Cast { people, routes, counting }
}

fn grant_llm(w: &W, route: &str) {
    let rec = w.store.deployments().expect("records").into_iter().find(|r| r.route == route).expect("record");
    let mut v = serde_json::to_value(&rec).expect("json");
    v["granted_llm"] = json!(true);
    let back: crate::store::DeploymentRecord = serde_json::from_value(v).expect("deserialize");
    assert!(back.granted_llm, "setup: the stored grant");
    w.store.put_deployment(&back).expect("put");
}

type Row = (&'static str, &'static str, bool);

/// Who may run what under each list. `user` is a signed-in caller who wrote none of it.
const TABLE: [(&str, &[Row]); 6] = [
    (
        "@publisher",
        &[
            ("user", "listed", true),
            ("user", "unlisted", false),
            ("user", "listed-by-grantee", false),
            ("user", "listed-by-agent", false),
            ("user", "unlisted-by-listed", false),
            ("user", "unlisted-by-agent", false),
            ("user", "moved-to-listed", false),
            ("user", "seeded", false),
            ("user", "seeded-replaced", false),
            ("user", "no-grant", true),
            ("user", "object-only", false),
            ("user", "compose-only", false),
            ("user", "event-only", false),
            ("user", "llm-only", false),
            ("user", "as-owner", true),
            ("user", "native", true),
            ("stranger", "unlisted", true),
            ("stranger", "unlisted-by-agent", true),
            ("stranger", "unlisted-by-listed", false),
            ("stranger", "object-only", true),
            ("stranger", "event-only", true),
            ("publisher", "listed-by-agent", true),
            ("publisher", "listed-by-grantee", false),
            ("publisher", "unlisted-by-listed", false),
            ("publisher", "moved-to-listed", false),
            ("grantee", "listed-by-grantee", false),
            ("grantee", "seeded-replaced", false),
            ("visitor", "unlisted", true),
            ("visitor", "listed-by-grantee", true),
            ("visitor", "seeded", true),
        ],
    ),
    (
        "seeded",
        &[
            ("user", "seeded", true),
            ("user", "seeded-replaced", false),
            ("grantee", "seeded-replaced", false),
            ("user", "listed", false),
            ("publisher", "listed", true),
        ],
    ),
    ("@publisher,seeded", &[("user", "listed", true), ("user", "seeded", true), ("user", "unlisted", false)]),
    // Owner and writer are both listed, and are not one account.
    (
        "@publisher,@grantee",
        &[("user", "listed", true), ("user", "listed-by-grantee", false), ("user", "seeded-replaced", false)],
    ),
    ("@publisher,@stranger", &[("user", "unlisted", true), ("user", "unlisted-by-listed", false)]),
    (
        "none",
        &[
            ("user", "listed", false),
            ("user", "seeded", false),
            ("publisher", "listed", true),
            ("user", "no-grant", true),
            ("user", "as-owner", true),
            ("visitor", "unlisted", true),
        ],
    ),
];

async fn rule_table(site: &Site) {
    let cast = cast(site).await;
    let mut found = Findings::default();
    let off = site.host(None);
    for (_, rows) in TABLE {
        for (who, verb, _) in rows.iter().filter(|(_, v, _)| cast.routes.contains_key(v)) {
            let r = run(&off, cast.tok(who), cast.route(verb)).await;
            assert_eq!(not_ran(&r, &format!("ran-{verb}")), None, "[{}] control: {who} runs {verb}", site.name);
        }
    }
    for (list, rows) in TABLE {
        let on = site.host(Some(&cast.list(list)));
        for (who, verb, runs) in rows.iter().filter(|(_, v, _)| cast.routes.contains_key(v)) {
            let what = format!("{list}: {who} calls {verb}");
            let before = cast.runs(&on, verb).await;
            let r = run(&on, cast.tok(who), cast.route(verb)).await;
            found.note(&what, if *runs { not_ran(&r, &format!("ran-{verb}")) } else { not_refused(&r) });
            if cast.counting.contains(verb) {
                let after = cast.runs(&on, verb).await;
                found
                    .check(&format!("{what}: {before} runs before, {after} after"), after == before + u64::from(*runs));
            }
        }
    }
    found.report(site);
}
cells!(
    trusted_the_rule_table_decides_who_runs_whose_code,
    trusted_the_rule_table_decides_who_runs_whose_code_under_process_isolation,
    rule_table
);

/// Only a save of the code by its owner makes it the owner's; a policy write does not.
async fn owner_saves(site: &Site) {
    let cast = cast(site).await;
    let on = site.host(Some(&cast.list("@publisher")));
    let (user, publisher) = (cast.tok("user"), cast.who("publisher"));
    let mut found = Findings::default();
    for verb in ["listed-by-grantee", "listed-by-agent", "moved-to-listed"] {
        let route = cast.route(verb);
        found.note(&format!("{verb}, as saved by another"), not_refused(&run(&on, user, route).await));
        share_write(&on, Some(&publisher.tok), route, &cast.who("grantee").sub).await;
        found.note(&format!("{verb}, after a policy write"), not_refused(&run(&on, user, route).await));
        save(&on, &publisher.tok, route, &counted("ran-again")).await;
        found.note(&format!("{verb}, saved by its owner"), not_ran(&run(&on, user, route).await, "ran-again"));
    }
    found.report(site);
}
cells!(
    trusted_a_save_by_the_listed_owner_ends_the_refusal,
    trusted_a_save_by_the_listed_owner_ends_the_refusal_under_process_isolation,
    owner_saves
);

/// Without the setting every verb of the table runs and is listed.
async fn unset(site: &Site) {
    let cast = cast(site).await;
    let off = site.host(None);
    let user = cast.tok("user");
    let listed = discovered(&off, user).await;
    for (verb, route) in &cast.routes {
        assert_eq!(not_ran(&run(&off, user, route).await, &format!("ran-{verb}")), None, "[{}] {verb}", site.name);
        assert!(listed.contains_key(route), "[{}] {verb} is listed", site.name);
    }
}
cells!(
    trusted_unset_every_verb_runs_and_is_listed,
    trusted_unset_every_verb_runs_and_is_listed_under_process_isolation,
    unset
);

/// A worker that is handed a value the boot refuses trusts nobody.
#[tokio::test(flavor = "multi_thread")]
async fn trusted_a_worker_with_a_refused_value_trusts_nobody_under_process_isolation() {
    let Some(site) = Site::isolated() else {
        return;
    };
    let cast = cast(&site).await;
    let mut found = Findings::default();
    for value in ["public", "", "none,seeded"] {
        let w = site.host_with(None, Some(value), ObjectBinding::Implicit);
        let own = run(&w, cast.tok("publisher"), cast.route("listed")).await;
        assert_eq!(not_ran(&own, "ran-listed"), None, "control: an author runs their own code");
        for verb in ["listed", "seeded"] {
            let r = run(&w, cast.tok("user"), cast.route(verb)).await;
            found.note(&format!("{value:?}: {verb}"), not_refused(&r));
        }
    }
    found.report(&site);
}

// ---- the ways in ------------------------------------------------------------------

/// A way to call a verb: its name on `{root}`, the deploy parameters, and the request on `{root}/1`.
struct Door {
    what: &'static str,
    verb: &'static str,
    extra: &'static str,
    method: &'static str,
    bare_object: bool,
}

const fn door(
    what: &'static str,
    verb: &'static str,
    extra: &'static str,
    method: &'static str,
    bare_object: bool,
) -> Door {
    Door { what, verb, extra, method, bare_object }
}

const DOORS: [Door; 10] = [
    door("a function", "peek", "kind=function", "GET", false),
    door("an action", "run", "kind=action", "POST", false),
    door("an HTTP function", "page", "kind=function&http=true", "GET", false),
    door("an HTTP action", "form", "kind=action&http=true", "POST", false),
    door("the get accessor", "get", "kind=function", "GET", true),
    door("the list accessor", "list", "kind=function", "GET", true),
    door("the update accessor", "update", "kind=action", "PUT", true),
    door("the set accessor", "set", "kind=action", "PATCH", true),
    door("the create accessor", "create", "kind=action", "POST", true),
    door("the delete accessor", "delete", "kind=action", "DELETE", true),
];

impl Door {
    /// Deploy this door's verb as `author`'s; the uri a caller sends to.
    async fn install(&self, w: &W, author: &Person) -> String {
        let root = uniq("tadoor");
        shared_obj(w, author, &format!("{root}/1")).await;
        let src = if self.extra.contains("http=true") {
            r#"function handle(i){ return {status: 200, body: "ran-door"}; }"#.to_string()
        } else {
            fn_src("ran-door")
        };
        let extra = format!("{}&exec=public", self.extra);
        w.must_deploy(&author.tok, &format!("{root}/%7Bid%7D:{}", self.verb), &extra, &src).await;
        if self.bare_object {
            format!("/act/{root}/1")
        } else {
            format!("/act/{root}/1:{}", self.verb)
        }
    }

    async fn call(&self, w: &W, uri: &str, tok: &str) -> Resp {
        let body = if self.method == "GET" { "" } else { r#"{"kept":"changed"}"# };
        send(w, self.method, uri, Some(tok), &[], "application/json", body).await
    }
}

/// The rule answers every way in, and a refused accessor neither runs nor falls back to the stored object.
async fn doors(site: &Site) {
    let (publisher, stranger, user) = (person("publisher"), person("stranger"), person("user"));
    let off = site.host(None);
    let mut uris = Vec::new();
    for d in &DOORS {
        let (good, bad) = (d.install(&off, &publisher).await, d.install(&off, &stranger).await);
        for uri in [&good, &bad] {
            let r = d.call(&off, uri, &user.tok).await;
            assert_eq!(not_ran(&r, "ran-door"), None, "[{}] control: {}", site.name, d.what);
        }
        uris.push((d, good, bad));
    }
    let on = site.host(Some(&format!("sub:{}", publisher.sub)));
    let mut found = Findings::default();
    for (d, good, bad) in &uris {
        let r = d.call(&on, good, &user.tok).await;
        found.note(&format!("{} of a listed author", d.what), not_ran(&r, "ran-door"));
        let r = d.call(&on, bad, &user.tok).await;
        found.note(&format!("{} of an unlisted author", d.what), not_refused(&r));
        if d.bare_object && d.method != "GET" {
            let kept = on.req("GET", bad, Some(&stranger.tok), None).await;
            found.check(&format!("{}: the object is unchanged ({})", d.what, kept.text), kept.json["kept"] == STORED);
        }
    }
    found.report(site);
}
cells!(trusted_every_way_in_asks_the_rule, trusted_every_way_in_asks_the_rule_under_process_isolation, doors);

/// A public counting action of `author` on a shared object: the object's name.
async fn action(w: &W, author: &Person, label: &str) -> String {
    let object = uniq("taact");
    shared_obj(w, author, &object).await;
    w.must_deploy(&author.tok, &format!("{object}:run"), "kind=action&exec=public", &counted(label)).await;
    object
}

async fn operation(w: &W, tok: &str, route: &str) -> Value {
    let prefer = [("prefer", "respond-async")];
    let r = send(w, "POST", &format!("/act/{route}"), Some(tok), &prefer, "application/json", "{}").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "an asynchronous start is answered as usual: {}", r.text);
    let name = r.json["name"].as_str().expect("name").to_string();
    for _ in 0..300 {
        let r = w.req("GET", &format!("/{name}"), Some(tok), None).await;
        if r.json["done"] == true {
            return r.json;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("operation {name} never finished");
}

async fn asynchronous(site: &Site) {
    let (publisher, stranger, user) = (person("publisher"), person("stranger"), person("user"));
    let off = site.host(None);
    let good = action(&off, &publisher, "ran-good").await;
    let bad = action(&off, &stranger, "ran-bad").await;
    let done = operation(&off, &user.tok, &format!("{bad}:run")).await;
    assert!(done.get("error").is_none_or(Value::is_null), "[{}] control: {done}", site.name);
    assert_eq!(off.num(&user.tok, &bad, "n").await, 1, "[{}] control: it ran", site.name);

    let on = site.host(Some(&format!("sub:{}", publisher.sub)));
    let mut found = Findings::default();
    let done = operation(&on, &user.tok, &format!("{good}:run")).await;
    found.check(&format!("a listed author's operation succeeds: {done}"), done.get("error").is_none_or(Value::is_null));
    let done = operation(&on, &user.tok, &format!("{bad}:run")).await;
    let error = done["error"].to_string();
    found.check(
        &format!("the operation ends with the refusal: {done}"),
        error.contains("forbidden") && error.contains(REFUSED),
    );
    found.check("the refused operation ran nothing", on.num(&user.tok, &bad, "n").await == 1);
    found.report(site);
}
cells!(
    trusted_an_asynchronous_call_ends_with_the_refusal,
    trusted_an_asynchronous_call_ends_with_the_refusal_under_process_isolation,
    asynchronous
);

async fn keyed(site: &Site) {
    let (publisher, user) = (person("publisher"), person("user"));
    let off = site.host(None);
    let object = action(&off, &publisher, "ran-keyed").await;
    let route = format!("{object}:run");
    let call = |w: &W, key: &str| {
        let (uri, key, st) = (format!("/act/{route}"), key.to_string(), W::from(w.st.clone(), w.store.clone(), None));
        let tok = user.tok.clone();
        async move {
            let extra = [("idempotency-key", key.as_str())];
            send(&st, "POST", &uri, Some(&tok), &extra, "application/json", "{}").await
        }
    };
    let (first, second) = (uniq("key"), uniq("key"));
    assert_eq!(not_ran(&call(&off, &first).await, "ran-keyed"), None, "[{}] control", site.name);
    assert_eq!(off.num(&user.tok, &object, "n").await, 1, "[{}] control: one run", site.name);

    let mut found = Findings::default();
    let nobody = site.host(Some("none"));
    found.note("a keyed call of an unlisted author's action", not_refused(&call(&nobody, &second).await));
    let widened = site.host(Some(&format!("sub:{}", publisher.sub)));
    found.note("the same key once the author is listed", not_ran(&call(&widened, &second).await, "ran-keyed"));
    let n = widened.num(&user.tok, &object, "n").await;
    found.check(&format!("the refusal stored no result, so the key's first run is the second one: n={n}"), n == 2);
    // The hosts share their claims: the key that has run is replayed.
    found.note("a replay", not_ran(&call(&widened, &second).await, "ran-keyed"));
    let n = widened.num(&user.tok, &object, "n").await;
    found.check(&format!("a replay runs nothing: n={n}"), n == 2);
    found.report(site);
}
cells!(
    trusted_a_refused_keyed_call_stores_no_result,
    trusted_a_refused_keyed_call_stores_no_result_under_process_isolation,
    keyed
);

fn answered(r: &Resp) -> bool {
    r.json["result"]["isError"] != json!(true) && r.json["result"].to_string().contains("ran-tool")
}

async fn facet(site: &Site) {
    let (publisher, stranger, user) = (person("publisher"), person("stranger"), person("user"));
    let off = site.host(None);
    let mut calls = Vec::new();
    for (tool, kind) in [("call_function", "function"), ("call_action", "action")] {
        for (author, runs) in [(&publisher, true), (&stranger, false)] {
            let route = format!("{}:run", uniq("tamcp"));
            off.must_deploy(&author.tok, &route, &format!("kind={kind}&exec=public"), &fn_src("ran-tool")).await;
            let r = mcp(&off, Some(&user.tok), tool, json!({"route": route})).await;
            assert!(answered(&r), "[{}] control: {tool}: {}", site.name, r.text);
            calls.push((tool, route, runs));
        }
    }
    let on = site.host(Some(&format!("sub:{}", publisher.sub)));
    let mut found = Findings::default();
    for (tool, route, runs) in calls {
        let r = mcp(&on, Some(&user.tok), tool, json!({"route": route})).await;
        let result = &r.json["result"];
        if runs {
            found.check(&format!("{tool}, a listed author: {}", r.text), answered(&r));
        } else {
            let problem = &result["structuredContent"];
            let refused = result["isError"] == json!(true)
                && problem["status"] == 403
                && problem["restact_code"] == "forbidden"
                && problem["detail"] == REFUSED;
            found.check(&format!("{tool}, an unlisted author: {}", r.text), refused && !r.text.contains("ran-tool"));
        }
    }
    found.report(site);
}
cells!(trusted_the_mcp_facet_asks_the_rule, trusted_the_mcp_facet_asks_the_rule_under_process_isolation, facet);

/// A caller who may not run the verb, or a verb whose required feature is missing, is answered as without the setting.
async fn earlier_answers(site: &Site) {
    let (stranger, user) = (person("stranger"), person("user"));
    let setup = site.host(None);
    let (closed, needy, plain) = (uniq("taclosed") + ":run", uniq("taneedy") + ":run", uniq("taplain") + ":run");
    setup.must_deploy(&stranger.tok, &closed, "kind=action&exec=owner", &fn_src("ran-closed")).await;
    let extra = "kind=action&exec=public&requires=event-subscriptions";
    setup.must_deploy(&stranger.tok, &needy, extra, &fn_src("ran-needy")).await;
    setup.must_deploy(&stranger.tok, &plain, "kind=action&exec=public", &fn_src("ran-plain")).await;
    let without_events = |list: Option<&str>| {
        let mut w = site.host(list);
        Arc::get_mut(&mut w.st).expect("sole owner").events_enabled = false;
        crate::discovery::refresh_advertised_features(&w.st);
        w
    };
    let (off, on) = (without_events(None), without_events(Some("none")));
    let mut found = Findings::default();
    for (what, route, status) in
        [("may not execute", &closed, StatusCode::FORBIDDEN), ("missing feature", &needy, StatusCode::NOT_IMPLEMENTED)]
    {
        let want = run(&off, Some(&user.tok), route).await;
        assert_eq!(want.status, status, "[{}] control: {what}: {}", site.name, want.text);
        let got = run(&on, Some(&user.tok), route).await;
        let same = got.status == want.status && ["restact_code", "detail"].iter().all(|k| got.json[k] == want.json[k]);
        found.check(&format!("{what} keeps its answer: {} vs {}", got.text, want.text), same);
    }
    found.note("the list is on", not_refused(&run(&on, Some(&user.tok), &plain).await));
    found.report(site);
}
cells!(
    trusted_the_earlier_refusals_keep_their_answers,
    trusted_the_earlier_refusals_keep_their_answers_under_process_isolation,
    earlier_answers
);

/// A verified delivery runs as nobody signed in, whatever credential came with it.
async fn deliveries(be: hooked::Be) {
    let Some(rig) = hooked::Rig::open(hooked::Opts::trusting(be, "none")) else {
        return;
    };
    let mut fails = Vec::new();
    let g = hooked::gated(&rig.st, "alice", "github", hooked::WHO, "").await;
    let bob = token_with("bob", json!({"exp": now_unix() + 3600}));
    let bearer = ("authorization".to_string(), format!("Bearer {bob}"));
    for (what, extra) in [("a delivery", None), ("a delivery with a credential", Some(bearer))] {
        let body = format!(r#"{{"id":"{}"}}"#, uniq("d"));
        let headers: Vec<_> = hooked::github(hooked::KEY, body.as_bytes()).into_iter().chain(extra).collect();
        let r = hooked::deliver(&rig.st, &g.route, body.as_bytes(), &headers).await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.text);
        assert_eq!(r.json["anon"], json!(true), "{what} runs as nobody signed in: {}", r.text);
    }
    let plain = format!("{}:run", uniq("taplain"));
    hooked::plain(&rig.st, "alice", &plain, "action", &fn_src("ran-plain"), "").await;

    let r = hooked::send(&rig.st, "GET", "/.well-known/restact", Some(&bob), "application/json", vec![], &[]).await;
    let listed = |route: &str| r.json["verbs"].as_array().is_some_and(|v| v.iter().any(|e| e["route"] == route));
    assert!(listed(&g.route), "a verb that checks a signature stays listed");
    if listed(&plain) {
        fails.push("the same author's plain verb is listed".to_string());
    }
    let uri = format!("/act/{plain}");
    let r = hooked::send(&rig.st, "POST", &uri, Some(&bob), "application/json", b"{}".to_vec(), &[]).await;
    if r.status != StatusCode::FORBIDDEN || r.json["detail"] != REFUSED {
        fails.push(format!("the same author's plain verb runs for a signed-in caller: {} {}", r.status, r.text));
    }
    let r = hooked::redeploy(&rig.st, "alice", &g, "github", hooked::WHO).await;
    assert!(!warned(&r.json), "a verb that checks a signature carries no warning: {}", r.text);
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn trusted_a_verified_delivery_runs_and_its_verb_stays_listed() {
    deliveries(hooked::Be::InProc).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn trusted_a_verified_delivery_runs_and_its_verb_stays_listed_under_process_isolation() {
    if have_runner() && host_binary().is_some() {
        deliveries(hooked::Be::Proc).await;
    }
}

// ---- composition ----------------------------------------------------------------------

/// A verb whose own author is trusted does not carry an untrusted one along.
async fn composition(site: &Site) {
    let (publisher, stranger, user) = (person("publisher"), person("stranger"), person("user"));
    let off = site.host(None);
    let good = action(&off, &publisher, "ran-good").await;
    let bad = action(&off, &stranger, "ran-bad").await;
    let bare = format!("{}:run", uniq("tabare"));
    let no_grant = "kind=action&exec=public&compose=deny&object=deny&event=deny&llm=deny";
    off.must_deploy(&stranger.tok, &bare, no_grant, &fn_src("ran-bare")).await;
    // Granted object and never uses it, so it runs below a caller that holds none.
    let idle = format!("{}:run", uniq("taidle"));
    off.must_deploy(&stranger.tok, &idle, "kind=action&exec=public", &fn_src("ran-idle")).await;
    let peek = format!("{}:peek", uniq("tapeek"));
    off.must_deploy(&stranger.tok, &peek, "kind=function&exec=public", &fn_src("ran-peek")).await;
    let by_pattern = format!("{bad}:{}", uniq("say").replace('-', ""));
    off.must_deploy(&stranger.tok, &by_pattern, "kind=action&exec=public", &counted("ran-pattern")).await;
    let pattern = format!("*:{}", by_pattern.split(':').nth(1).expect("verb name"));

    let (good, bad_route) = (format!("{good}:run"), format!("{bad}:run"));
    let caught = format!(
        r#"function invoke(i){{ try {{ return compose("{bad_route}",""); }} catch(e) {{ return "caught:"+(e.code||e.message); }} }}"#
    );
    // Each parent is the publisher's: what it calls, its other parameters, its source, the child's answer, and what a
    // host that lists only the publisher answers.
    enum Want {
        Runs,
        Refused,
        Caught,
    }
    let mut parents = Vec::new();
    for (what, calls, extra, src, label, want) in [
        ("a listed author's verb", good.as_str(), "", pass_src(&good), "ran-good", Want::Runs),
        ("an ungranted verb", bare.as_str(), "", pass_src(&bare), "ran-bare", Want::Runs),
        ("an untrusted verb", bad_route.as_str(), "", pass_src(&bad_route), "ran-bad", Want::Refused),
        ("an untrusted verb, caught", bad_route.as_str(), "", caught, "ran-bad", Want::Caught),
        (
            "one below a caller without object",
            idle.as_str(),
            "&object=deny",
            pass_src(&idle),
            "ran-idle",
            Want::Refused,
        ),
        ("one reached by a pattern", pattern.as_str(), "", pass_src(&by_pattern), "ran-pattern", Want::Refused),
    ] {
        let route = format!("{}:go", uniq("tapar"));
        let extra = format!("kind=action&exec=public&calls={calls}{extra}");
        off.must_deploy(&publisher.tok, &route, &extra, &src).await;
        parents.push((what, "POST", route, label, want));
    }
    let two = format!("{}:go", uniq("tapar"));
    let below = parents[2].2.clone();
    off.must_deploy(&publisher.tok, &two, &format!("kind=action&exec=public&calls={below}"), &pass_src(&below)).await;
    parents.push(("one two levels down", "POST", two, "ran-bad", Want::Refused));
    let page = format!("{}:page", uniq("tapar"));
    off.must_deploy(&publisher.tok, &page, &format!("kind=function&exec=public&calls={peek}"), &pass_src(&peek)).await;
    parents.push(("an untrusted function", "GET", page, "ran-peek", Want::Refused));

    let tok = Some(user.tok.as_str());
    for (what, method, route, label, _) in &parents {
        let r = off.req(method, &format!("/act/{route}"), tok, (*method == "POST").then(|| json!({}))).await;
        assert_eq!(not_ran(&r, label), None, "[{}] control: {what}", site.name);
    }
    let on = site.host(Some(&format!("sub:{}", publisher.sub)));
    let before = on.num(&user.tok, &bad, "n").await;
    let mut found = Findings::default();
    for (what, method, route, label, want) in &parents {
        let r = on.req(method, &format!("/act/{route}"), tok, (*method == "POST").then(|| json!({}))).await;
        found.note(
            what,
            match want {
                Want::Runs => not_ran(&r, label),
                Want::Refused => not_refused(&r),
                Want::Caught => not_ran(&r, "caught:").or_else(|| not_ran(&r, "forbidden")),
            },
        );
    }
    let after = on.num(&user.tok, &bad, "n").await;
    found.check(&format!("nothing of the untrusted verbs ran: {before} then {after}"), before == after);
    found.report(site);
}
cells!(
    trusted_a_trusted_verb_does_not_carry_an_untrusted_one,
    trusted_a_trusted_verb_does_not_carry_an_untrusted_one_under_process_isolation,
    composition
);

// ---- lent frames ------------------------------------------------------------------------

/// Below a verb that runs as its owner the principal is the lender, and the earlier refusals come first.
async fn below_an_owner_switch(site: &Site) {
    let (publisher, stranger, lender, user) =
        (person("publisher"), person("stranger"), person("lender"), person("user"));
    let off = site.host(None);
    let mut parents = BTreeMap::new();
    for (what, author) in [
        ("own", &lender),
        ("listed", &publisher),
        ("unlisted", &stranger),
        ("grantee's", &lender),
        ("agent's", &lender),
    ] {
        let child = format!("{}:run", action(&off, author, &format!("ran-{what}")).await);
        let parent = format!("{}:go", uniq("talend"));
        let extra = format!("kind=action&runs_as=owner&exec=public&calls={child}");
        off.must_deploy(&lender.tok, &parent, &extra, &pass_src(&child)).await;
        parents.insert(what, (parent, child));
    }
    // A pattern pins no owner.
    let far = format!("{}:{}", uniq("tafar"), uniq("say").replace('-', ""));
    off.must_deploy(&stranger.tok, &far, "kind=action&exec=public", &fn_src("ran-far")).await;
    let parent = format!("{}:go", uniq("talend"));
    let extra = format!("kind=action&runs_as=owner&exec=public&calls=*:{}", far.split(':').nth(1).expect("verb"));
    off.must_deploy(&lender.tok, &parent, &extra, &pass_src(&far)).await;
    parents.insert("unchosen", (parent, far));

    let tok = Some(user.tok.as_str());
    for what in ["own", "listed", "unlisted", "grantee's", "agent's"] {
        let r = run(&off, tok, &parents[what].0).await;
        assert_eq!(not_ran(&r, &format!("ran-{what}")), None, "[{}] control: {what}", site.name);
    }
    share_write(&off, Some(&lender.tok), &parents["grantee's"].1, &publisher.sub).await;
    save(&off, &publisher.tok, &parents["grantee's"].1, &counted("ran-again")).await;
    let (_id, delegated) = off.grant(&lender.tok, &publisher.sub, false).await;
    save(&off, &delegated, &parents["agent's"].1, &counted("ran-again")).await;

    let mut found = Findings::default();
    for (list, listed_runs) in [(format!("sub:{}", publisher.sub), true), ("none".to_string(), false)] {
        let on = site.host(Some(&list));
        let lists = if listed_runs { "with the publisher listed" } else { "with nobody listed" };
        let r = run(&on, tok, &parents["own"].0).await;
        found.note(&format!("{lists}: the lender's own code"), not_ran(&r, "ran-own"));
        let r = run(&on, tok, &parents["listed"].0).await;
        found.note(
            &format!("{lists}: the publisher's code"),
            if listed_runs { not_ran(&r, "ran-listed") } else { not_refused(&r) },
        );
        let r = run(&on, tok, &parents["unlisted"].0).await;
        found.note(&format!("{lists}: a stranger's code"), not_refused(&r));
        for (what, status) in [
            ("grantee's", StatusCode::SERVICE_UNAVAILABLE),
            ("agent's", StatusCode::FORBIDDEN),
            ("unchosen", StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let want = run(&off, tok, &parents[what].0).await;
            assert_eq!(want.status, status, "[{}] control: {what}: {}", site.name, want.text);
            let got = run(&on, tok, &parents[what].0).await;
            let same =
                got.status == want.status && ["restact_code", "detail"].iter().all(|k| got.json[k] == want.json[k]);
            found.check(&format!("{lists}: {what} keeps its answer: {} vs {}", got.text, want.text), same);
        }
    }
    found.report(site);
}
cells!(
    trusted_below_an_owner_switch_the_lender_is_the_principal,
    trusted_below_an_owner_switch_the_lender_is_the_principal_under_process_isolation,
    below_an_owner_switch
);

/// Create `{root}/{id}`; what its hook left on `mark`.
async fn hooked_create(w: &W, by: &Person, root: &str, id: &str, mark: &str, what: &str) -> String {
    let r = w.req("PUT", &format!("/act/{root}/{id}"), Some(&by.tok), Some(json!({"v": "1"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "a hook never blocks a create: {}", r.text);
    w.text(&by.tok, mark, &format!("{what}_{id}")).await
}

/// A hook's root always runs; what it composes is judged against the hook's owner.
async fn hook_children(site: &Site) {
    let (publisher, stranger, registrant) = (person("publisher"), person("stranger"), person("registrant"));
    let off = site.host(None);
    let mark = uniq("tamark");
    shared_obj(&off, &registrant, &mark).await;
    let mut hooks = Vec::new();
    for (what, author, runs) in
        [("own", &registrant, true), ("listed", &publisher, true), ("unlisted", &stranger, false)]
    {
        let child = format!("{}:run", action(&off, author, &format!("ran-{what}")).await);
        let root = uniq("tahook");
        let src = format!(
            r#"function invoke(i){{ var r; try {{ r = compose("{child}",""); }} catch(e) {{ r = "caught:"+(e.code||e.message); }} obj.setAt("{mark}", "{what}_"+obj.path().split("/")[1], "root:"+r); return "ok"; }}"#
        );
        let extra = format!("kind=action&calls={child}");
        off.must_deploy(&registrant.tok, &format!("{root}/%7Bid%7D:onCreate"), &extra, &src).await;
        hooks.push((what, root, runs));
    }
    for (what, root, _) in &hooks {
        let seen = hooked_create(&off, &registrant, root, "1", &mark, what).await;
        assert_eq!(seen, format!("root:ran-{what}"), "[{}] control: {what}", site.name);
    }
    let on = site.host(Some(&format!("sub:{}", publisher.sub)));
    let mut found = Findings::default();
    for (what, root, runs) in &hooks {
        let seen = hooked_create(&on, &registrant, root, "2", &mark, what).await;
        found.check(&format!("the hook's root runs ({what}): {seen:?}"), seen.starts_with("root:"));
        let want = if *runs {
            seen == format!("root:ran-{what}")
        } else {
            seen.starts_with("root:caught:") && seen.contains("forbidden")
        };
        found.check(&format!("the composed child, {what}: {seen:?}"), want);
    }
    found.report(site);
}
cells!(
    trusted_a_hook_runs_and_its_children_are_judged,
    trusted_a_hook_runs_and_its_children_are_judged_under_process_isolation,
    hook_children
);

/// A stored registration whose target its registrant does not trust records the refusal and fires nothing.
async fn firings(site: &Site) {
    let (publisher, stranger, registrant) = (person("publisher"), person("stranger"), person("registrant"));
    let off = site.host(None);
    let topic = uniq("tatopic");
    off.obj(&registrant.tok, &topic).await;
    let mut regs = Vec::new();
    for (what, author, runs) in
        [("own", &registrant, true), ("listed", &publisher, true), ("unlisted", &stranger, false)]
    {
        for kind in ["schedules", "subscriptions"] {
            let object = action(&off, author, &format!("ran-{what}")).await;
            let target = format!("{object}:run");
            let id = match kind {
                "schedules" => off.schedule(&registrant.tok, &target).await,
                _ => off.subscription(&registrant.tok, &topic, &target).await,
            };
            regs.push((format!("{kind}, {what}"), kind, id, object, runs));
        }
    }
    off.sweep().await;
    off.deliver(&topic).await;
    for (what, kind, id, object, _) in &regs {
        assert_eq!(off.num(&registrant.tok, object, "n").await, 1, "[{}] control: {what} fires", site.name);
        assert_eq!(outcome(&off, kind, id, &registrant.tok).await["lastOutcome"], "ok", "[{}] {what}", site.name);
    }
    let on = site.host(Some(&format!("sub:{}", publisher.sub))).holding(&off);
    // Later than every firing of the first host, whose claims this one shares.
    on.clock.store(off.clock.load(Ordering::SeqCst) + 1_000_000, Ordering::SeqCst);
    on.seq.store(off.seq.load(Ordering::SeqCst) + 1_000, Ordering::SeqCst);
    on.sweep().await;
    on.deliver(&topic).await;
    let mut found = Findings::default();
    for (what, kind, id, object, runs) in &regs {
        let n = on.num(&registrant.tok, object, "n").await;
        let rec = outcome(&on, kind, id, &registrant.tok).await;
        if *runs {
            found.check(&format!("{what} fires: n={n} {rec}"), n == 2 && rec["lastOutcome"] == "ok");
        } else {
            let refused = rec["lastOutcome"] == "error" && rec["lastError"]["code"] == "forbidden";
            found.check(&format!("{what} records the refusal: n={n} {rec}"), n == 1 && refused);
        }
    }
    found.report(site);
}
cells!(trusted_a_firing_records_the_refusal, trusted_a_firing_records_the_refusal_under_process_isolation, firings);

async fn outcome(w: &W, kind: &str, id: &str, tok: &str) -> Value {
    let r = w.req("GET", &format!("/act/{kind}/{id}"), Some(tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "{kind} {id}: {}", r.text);
    r.json
}

// ---- what is listed ----------------------------------------------------------------------

/// The routes discovery lists to a caller, with `ownedByCaller`.
async fn discovered(w: &W, tok: Option<&str>) -> BTreeMap<String, Value> {
    let r = w.req("GET", "/.well-known/restact", tok, None).await;
    assert_eq!(r.status, StatusCode::OK, "discovery: {}", r.text);
    let verbs = r.json["verbs"].as_array().expect("verbs");
    verbs.iter().map(|v| (v["route"].as_str().expect("route").to_string(), v["ownedByCaller"].clone())).collect()
}

/// Every surface that lists verbs agrees with what a call answers, except that an owner sees their own verb.
async fn lists(site: &Site) {
    let cast = cast(site).await;
    let off = site.host(None);
    // The probe is the publisher's, so it may run for everybody once they are listed.
    let probe = format!("{}:shape", uniq("taprobe"));
    let src = r#"function invoke(i){ return JSON.stringify(obj.shapeAt(i).verbs); }"#;
    off.must_deploy(&cast.who("publisher").tok, &probe, "kind=action&exec=public", src).await;

    let on = site.host(Some(&cast.list("@publisher")));
    let mut found = Findings::default();
    let rows: &[(&str, &[&str], &[&str])] = &[
        (
            "user",
            &["listed", "no-grant", "as-owner", "native"],
            &[
                "unlisted",
                "listed-by-grantee",
                "listed-by-agent",
                "unlisted-by-listed",
                "moved-to-listed",
                "seeded",
                "seeded-replaced",
                "object-only",
                "compose-only",
                "event-only",
                "llm-only",
            ],
        ),
        (
            "stranger",
            &["listed", "unlisted", "unlisted-by-listed", "unlisted-by-agent"],
            &["seeded", "moved-to-listed"],
        ),
        ("publisher", &["listed", "listed-by-grantee", "listed-by-agent", "moved-to-listed"], &["unlisted"]),
        ("grantee", &["listed"], &["listed-by-grantee", "seeded-replaced", "unlisted"]),
        ("visitor", &["listed", "unlisted", "listed-by-grantee", "seeded", "seeded-replaced", "object-only"], &[]),
    ];
    for (who, shown, hidden) in rows {
        for (host, setting) in [(&off, false), (&on, true)] {
            let tok = cast.tok(who);
            let discovery = discovered(host, tok).await;
            let openapi = host.req("GET", "/openapi.json", tok, None).await;
            assert_eq!(openapi.status, StatusCode::OK, "openapi: {}", openapi.text);
            let documented = |route: &str| {
                openapi.json["paths"].as_object().is_some_and(|p| p.keys().any(|k| k.ends_with(&format!("/{route}"))))
            };
            let facet = mcp(host, tok, "list_verbs", json!({})).await;
            let tools = facet.json["result"]["structuredContent"]["verbs"].as_array().cloned().unwrap_or_default();
            for (verb, listed) in shown.iter().map(|v| (v, true)).chain(hidden.iter().map(|v| (v, !setting))) {
                let Some(route) = cast.routes.get(verb) else {
                    continue;
                };
                let object = route.split(':').next().expect("object");
                let uri = format!("/act/{probe}");
                let shape = send(host, "POST", &uri, tok, &[], "text/plain", object).await;
                let mut answers = vec![
                    ("discovery", discovery.contains_key(route)),
                    ("openapi", documented(route)),
                    ("list_verbs", tools.iter().any(|v| v["route"] == json!(route))),
                ];
                // Only these have an object a shape can be read from.
                if cast.counting.contains(verb) {
                    assert_eq!(shape.status, StatusCode::OK, "[{}] the probe answers {who}: {}", site.name, shape.text);
                    answers.push(("shape", shape.text.contains("run")));
                }
                for (surface, got) in answers {
                    let what = format!("{surface} lists {verb} to {who}: {got}, want {listed}");
                    if setting {
                        found.check(&what, got == listed);
                    } else {
                        assert!(got == listed, "[{}] control: {what}; shape {}", site.name, shape.text);
                    }
                }
            }
        }
    }
    let own = discovered(&on, cast.tok("publisher")).await;
    let marked = |verb: &str| own.get(cast.route(verb)).cloned().unwrap_or(Value::Null);
    assert_eq!(marked("listed"), json!(true), "[{}] control: the marker of an own verb", site.name);
    let grantee = marked("listed-by-grantee");
    found.check(&format!("ownedByCaller where a grantee saved the code: {grantee}"), grantee == json!(false));
    found.report(site);
}
cells!(
    trusted_every_list_agrees_with_what_a_call_answers,
    trusted_every_list_agrees_with_what_a_call_answers_under_process_isolation,
    lists
);

/// The refusal of an object delete names a foreign verb only to a caller whose discovery lists it.
async fn delete_text(site: &Site) {
    let (publisher, stranger, user) = (person("publisher"), person("stranger"), person("user"));
    let setup = site.host(None);
    let mut objects = Vec::new();
    for (author, named) in [(&publisher, true), (&stranger, false)] {
        let object = uniq("tadel");
        setup.obj(&user.tok, &object).await;
        let route = format!("{object}:run");
        setup.must_deploy(&author.tok, &route, "kind=action&exec=public", &fn_src("ran-bound")).await;
        objects.push((object, route, named));
    }
    let list = format!("sub:{}", publisher.sub);
    let off = site.host_with(None, None, ObjectBinding::Strict);
    let on = site.host_with(Some(&list), Some(&list), ObjectBinding::Strict);
    let mut found = Findings::default();
    for (object, route, named) in &objects {
        for (w, setting) in [(&off, false), (&on, true)] {
            let r = w.req("DELETE", &format!("/act/{object}"), Some(&user.tok), None).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] the verb keeps its object: {}", site.name, r.text);
            let detail = r.json["detail"].as_str().unwrap_or("");
            assert!(detail.contains("you may not manage"), "[{}] {}", site.name, r.text);
            if setting {
                found.check(&format!("named={named}: {detail}"), detail.contains(route.as_str()) == *named);
            } else {
                assert!(detail.contains(route.as_str()), "[{}] control: the verb is named: {detail}", site.name);
            }
        }
    }
    found.report(site);
}
cells!(
    trusted_a_delete_refusal_names_only_a_listed_verb,
    trusted_a_delete_refusal_names_only_a_listed_verb_under_process_isolation,
    delete_text
);

// ---- what authors are told ------------------------------------------------------------------

fn warned(created: &Value) -> bool {
    created["warnings"].as_array().is_some_and(|w| w.iter().any(|t| t == WARNED))
}

#[tokio::test(flavor = "multi_thread")]
async fn trusted_a_deploy_warns_an_author_whose_verb_others_are_refused() {
    for b in bk() {
        let Some(site) = Site::over(b.name, b.store.clone()) else {
            return;
        };
        let (publisher, stranger, agent) = (person("publisher"), person("stranger"), person("agent"));
        let off = site.host(None);
        let (_id, delegated) = off.grant(&publisher.tok, &agent.sub, false).await;
        let listed = format!("sub:{}", publisher.sub);
        let bare = "kind=action&compose=deny&object=deny&event=deny&llm=deny";
        let rows = [
            ("an unlisted author", &stranger.tok, "run", "kind=action", listed.as_str(), true),
            ("an unlisted author's function", &stranger.tok, "peek", "kind=function", listed.as_str(), true),
            ("a listed author's agent", &delegated, "run", "kind=action", listed.as_str(), true),
            ("an author when nobody is listed", &publisher.tok, "run", "kind=action", "none", true),
            ("a listed author", &publisher.tok, "run", "kind=action", listed.as_str(), false),
            (
                "a verb that runs as its owner",
                &stranger.tok,
                "run",
                "kind=action&runs_as=owner",
                listed.as_str(),
                false,
            ),
            ("a verb with no grant", &stranger.tok, "run", bare, listed.as_str(), false),
            ("a lifecycle hook", &stranger.tok, "onCreate", "kind=action", listed.as_str(), false),
        ];
        let mut found = Findings::default();
        for (what, tok, verb, extra, list, want) in rows {
            for setting in [None, Some(list)] {
                let route = format!("{}/%7Bid%7D:{verb}", uniq("tawarn"));
                let r = site.host(setting).deploy(tok, &route, extra, &fn_src("ran-warn")).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{}] {what}: {}", site.name, r.text);
                let want = want && setting.is_some();
                found.check(&format!("{what}, list {setting:?}, want {want}: {}", r.text), warned(&r.json) == want);
            }
        }
        found.report(&site);
    }
}

/// A grantee who saves another's verb is told that nobody signed in runs it; one who overrides an inherited verb owns it.
#[tokio::test(flavor = "multi_thread")]
async fn trusted_a_deploy_warns_a_grantee_and_an_override() {
    for b in bk() {
        let Some(site) = Site::over(b.name, b.store.clone()) else {
            return;
        };
        let (publisher, stranger) = (person("publisher"), person("stranger"));
        let off = site.host(None);
        let shared = format!("{}:run", uniq("tawarn"));
        let extra = "kind=action&exec=public";
        off.must_deploy(&publisher.tok, &shared, extra, &fn_src("ran-warn")).await;
        share_write(&off, Some(&publisher.tok), &shared, &stranger.sub).await;
        let root = uniq("tawarn");
        let inherited = format!("{root}/%7Bid%7D:run");
        off.must_deploy(&publisher.tok, &inherited, extra, &fn_src("ran-warn")).await;
        // Whoever may read an inherited verb's code may save over it.
        let open = json!({"read": ["public"], "execute": ["public"], "write": ["owner"]});
        let r = off.req("PUT", &format!("/act/{inherited}/policy"), Some(&publisher.tok), Some(open)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "setup {inherited}: {}", r.text);
        let mut found = Findings::default();
        for (setting, id) in [(false, "1"), (true, "2")] {
            let w = site.host(setting.then(|| format!("sub:{}", publisher.sub)).as_deref());
            let r = w.deploy(&stranger.tok, &shared, "kind=action", &fn_src(&format!("ran-{id}"))).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] a grantee redeploys: {}", site.name, r.text);
            let told = r.json["warnings"].as_array().is_some_and(|l| l.iter().any(|t| t == WARNED_NOT_OWNER));
            found.check(&format!("a grantee, list set {setting}: {}", r.text), told == setting && !warned(&r.json));
            let uri = format!("/act/{root}/{id}:run/code");
            let r = w.src("PUT", &uri, &stranger.tok, &fn_src("ran-override")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{}] an override: {}", site.name, r.text);
            found.check(&format!("an override, list set {setting}: {}", r.text), warned(&r.json) == setting);
        }
        found.report(&site);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn trusted_a_registration_that_would_never_fire_is_refused() {
    for b in bk() {
        let Some(site) = Site::over(b.name, b.store.clone()) else {
            return;
        };
        let (publisher, stranger, registrant) = (person("publisher"), person("stranger"), person("registrant"));
        let off = site.host(None);
        let topic = uniq("tatopic");
        off.obj(&registrant.tok, &topic).await;
        let as_owner = format!("{}:run", uniq("taown"));
        let extra = "kind=action&exec=public&runs_as=owner";
        off.must_deploy(&stranger.tok, &as_owner, extra, &fn_src("ran-owner")).await;
        let targets = [
            ("the registrant's own verb", format!("{}:run", action(&off, &registrant, "ran-own").await), true),
            ("a listed author's verb", format!("{}:run", action(&off, &publisher, "ran-listed").await), true),
            ("a verb that runs as its owner", as_owner, true),
            ("an unlisted author's verb", format!("{}:run", action(&off, &stranger, "ran-unlisted").await), false),
        ];
        let on = site.host(Some(&format!("sub:{}", publisher.sub)));
        let mut found = Findings::default();
        for (what, target, admitted) in &targets {
            for (kind, body) in [
                ("schedules", json!({"target": target, "intervalSeconds": 10})),
                ("subscriptions", json!({"target": target, "topic": topic})),
            ] {
                let uri = format!("/act/{kind}");
                let r = off.req("POST", &uri, Some(&registrant.tok), Some(body.clone())).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{}] control: {kind}, {what}: {}", site.name, r.text);
                let before = on.st.regs.snapshot().len();
                let r = on.req("POST", &uri, Some(&registrant.tok), Some(body)).await;
                let stored = on.st.regs.snapshot().len() - before;
                let holds = if *admitted {
                    r.status == StatusCode::CREATED && stored == 1
                } else {
                    r.status == StatusCode::FORBIDDEN
                        && r.json["restact_code"] == "forbidden"
                        && r.json["detail"] == NEVER_FIRES
                        && stored == 0
                };
                found.check(&format!("{kind}, {what}: {} {}", r.status, r.text), holds);
            }
        }
        found.report(&site);
    }
}
