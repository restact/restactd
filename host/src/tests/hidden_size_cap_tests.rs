//! restactd#2414: for a caller who may neither read nor write what is stored, a write that breaks an object cap
//! by itself answers exactly as at an absent path, and nothing is stored or published. So does a bound write
//! by a caller at their object-count limit.
//!
//! Every case runs on [`backends`] (Mem, Fs and, under `--features postgres` with `RESTACT_DATABASE_URL`,
//! PostgreSQL) and reports all failing cells together. The set-at-if cells need the obj-probe artifact.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::{header, Request};
use serde_json::{json, Map, Value};

use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::{Attrs, FsStore, MemStore, Store};
use crate::tests::grants_tests::{backends, backends_with_spare, token, token_with, Backend};
use crate::tests::object_parsed_cap_tests::records;
use crate::tests::path_depth_tests::{have_probe, name, report, rig_on, scratch, spec, Rig, Verb, JSON};
use crate::wasm_exec::{check_object_size_stamped, NativeCtx, NativeHandler};

#[path = "hidden_size_cap_binary_tests.rs"]
mod binary;

const PATCH_JSON: &str = "application/merge-patch+json";
const HIDING: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

// ---- the writes ------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cap {
    Properties,
    Bytes,
    Parsed,
}

const EVERY_CAP: [Cap; 3] = [Cap::Properties, Cap::Bytes, Cap::Parsed];

impl Cap {
    /// The members of a write of size `n`.
    fn members(self, n: usize) -> Attrs {
        match self {
            Cap::Properties => (0..n).map(|i| (format!("p{i}"), json!(1))).collect(),
            Cap::Bytes => Attrs::from([("k".to_string(), Value::from("x".repeat(n)))]),
            Cap::Parsed => Attrs::from([("k".to_string(), records(n))]),
        }
    }

    /// What the refusal says of this cap, so a cell cannot pass on another one.
    fn says(self) -> &'static str {
        match self {
            Cap::Properties => "properties",
            Cap::Bytes => "object data is",
            Cap::Parsed => "24 MiB",
        }
    }

    /// The smallest `n` over the cap once the creator's `$owner` is stamped.
    fn over(self, creator: &str) -> usize {
        let over = |n| check_object_size_stamped(&self.members(n), None, Some(creator)).is_err();
        let (mut lo, mut hi) = match self {
            Cap::Properties => (1, 4096),
            Cap::Bytes => (1, 2 << 20),
            Cap::Parsed => (1, 100_000),
        };
        assert!(!over(lo) && over(hi), "{self:?}: the search range holds the edge");
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if over(mid) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Channel {
    Put,
    /// PATCH, served by the `:set` accessor.
    Patch,
    Set,
    SetAt,
    SetAtIf,
    /// `set-at-if` expecting a value where there is none.
    SetAtIfStale,
    SetSubject,
    /// `set-at`, `set-subject-at` and `set-at-if` naming the bound object.
    SetAtBound,
    SetSubjectAtBound,
    SetAtIfBound,
}

impl Channel {
    /// Only a data-plane PUT carries more than one property in a write.
    fn reaches(self, cap: Cap) -> bool {
        self == Channel::Put || cap != Cap::Properties
    }

    /// (method, uri, content type, body) writing `members` to `path`; a verb channel writes its one value to `k`.
    fn request(self, home: &str, path: &str, members: &Attrs) -> (&'static str, String, &'static str, String) {
        let value = || members.get("k").cloned().expect("a single value");
        let op = |op: &str| json!({ "op": op, "path": path, "value": value() }).to_string();
        match self {
            Channel::Put => {
                let body: Map<String, Value> = members.clone().into_iter().collect();
                ("PUT", format!("/act/{path}"), JSON, Value::Object(body).to_string())
            }
            Channel::Patch => ("PATCH", format!("/act/{path}"), PATCH_JSON, op("set")),
            Channel::Set => ("POST", format!("/act/{path}:nat"), JSON, op("set")),
            Channel::SetAt => ("POST", format!("/act/{home}/x:nat"), JSON, op("set-at")),
            Channel::SetAtBound => ("POST", format!("/act/{path}:nat"), JSON, op("set-at")),
            Channel::SetSubject | Channel::SetSubjectAtBound => {
                let op = if self == Channel::SetSubject { "set-subject" } else { "set-subject-at" };
                ("POST", format!("/act/{path}:nat"), JSON, json!({ "op": op, "path": path }).to_string())
            }
            Channel::SetAtIfBound => {
                ("POST", format!("/act/{path}:run"), "text/plain", format!("cas {path} k {} -", value()))
            }
            Channel::SetAtIf | Channel::SetAtIfStale => {
                let expected = if self == Channel::SetAtIf { "-" } else { "t:zz" };
                ("POST", format!("/act/{home}/x:run"), "text/plain", format!("cas {path} k {} {expected}", value()))
            }
        }
    }
}

/// Writes the input's `value` (or the caller's subject) to `k`, and answers with the write's own refusal;
/// with `catch`, goes on and reports the refusal's code.
fn writer() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input: Value = serde_json::from_slice(ctx.input()).expect("input");
        let value = &input["value"];
        let path = || input["path"].as_str().expect("path");
        let wrote = match input["op"].as_str() {
            Some("set") => ctx.set_value("k", value),
            Some("set-subject") => ctx.set_subject("k"),
            Some("set-subject-at") => ctx.set_subject_at(path(), "k"),
            _ => ctx.set_value_at(path(), "k", value),
        };
        match wrote {
            Err(e) if input["catch"] == true => Ok(format!("{CAUGHT}{}", e.code).into_bytes()),
            wrote => {
                wrote?;
                Ok(b"ok".to_vec())
            }
        }
    })
}

/// The verbs every channel needs: `:set` and `:nat` on the targets, `:nat` and `:run` bound elsewhere.
async fn deploy(r: &Rig, wasm: Option<&[u8]>, root: &str, home: &str) {
    for (pattern, verb) in [(root, "set"), (root, "nat"), (home, "nat")] {
        r.exec.register_native_verb(&format!("{pattern}/{{id}}:{verb}"), spec(&r.owner), writer());
    }
    if let Some(w) = wasm {
        Verb::Guest(w).deploy_as(r, &format!("{home}/{{id}}"), "run", spec(&r.owner)).await;
    }
}

const CAUGHT: &str = "refused at the call: ";

// ---- what stands above, and what is stored -----------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Above {
    Nothing,
    /// An ancestor that admits the caller's creations; the object's own policy hides it.
    Admits,
    /// An ancestor the caller may neither read nor create under.
    Private,
}

const EVERY_ABOVE: [Above; 3] = [Above::Nothing, Above::Admits, Above::Private];

impl Above {
    fn seed(self, r: &Rig, root: &str) {
        let write = match self {
            Above::Nothing => return,
            Above::Admits => "public",
            Above::Private => "owner",
        };
        let policy = format!(r#"{{"inherit":true,"read":["owner"],"write":["{write}"],"delete":["owner"]}}"#);
        let row = Attrs::from([("$policy".to_string(), Value::from(policy)), owner(r)]);
        r.st.store.put_attrs(root, &row).expect("seed the ancestor");
    }
}

fn owner(r: &Rig) -> (String, Value) {
    ("$owner".to_string(), Value::from(r.owner.clone()))
}

/// A row the caller cannot read, holding `content`, with an owner or with none.
fn hidden(r: &Rig, path: &str, above: Above, owned: bool, content: &Attrs) -> Attrs {
    let mut row = content.clone();
    if above != Above::Private {
        row.insert("$policy".into(), Value::from(HIDING));
    }
    if owned {
        row.extend([owner(r)]);
    }
    r.st.store.put_attrs(path, &row).expect("seed");
    row
}

fn small() -> Attrs {
    Attrs::from([("h".to_string(), Value::from("v"))])
}

// ---- the answer ------------------------------------------------------------------------------------

/// The whole answer but its date and request ids, the path written `{p}`.
#[derive(PartialEq)]
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: String,
}

impl Answer {
    pub(crate) fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub(crate) fn brief(&self) -> String {
        let v: Value = serde_json::from_str(&self.body).unwrap_or(Value::Null);
        match v["restact_code"].as_str() {
            Some(code) => format!("{} {code} {}", self.status, clip(v["detail"].as_str().unwrap_or_default())),
            None => format!("{} {}", self.status, clip(&self.body)),
        }
    }
}

fn clip(s: &str) -> String {
    s.chars().take(160).collect()
}

/// Sends the channel's write as `who`, with an optional extra header.
async fn send(r: &Rig, who: &str, home: &str, channel: Channel, path: &str, members: &Attrs, if_match: bool) -> Answer {
    let (method, uri, ctype, body) = channel.request(home, path, members);
    answer(r, who, path, (method, &uri, ctype, body), if_match).await
}

/// Sends (method, uri, content type, body) as `who`, writing `path` as `{p}` in the answer.
async fn answer(r: &Rig, who: &str, path: &str, request: (&str, &str, &str, String), if_match: bool) -> Answer {
    let (method, uri, ctype, body) = request;
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {who}"))
        .header(header::CONTENT_TYPE, ctype);
    if if_match {
        req = req.header(header::IF_MATCH, "\"x\"");
    }
    let req = req.body(axum::body::Body::from(body)).expect("request");
    let resp = tower::ServiceExt::oneshot(crate::grants::test_router(&r.st), req).await.expect("response");
    let status = resp.status().as_u16();
    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(n, _)| !matches!(n.as_str(), "date" | "x-request-id" | "request-id" | "traceparent"))
        .map(|(n, v)| (n.to_string(), String::from_utf8_lossy(v.as_bytes()).replace(path, "{p}")))
        .collect();
    headers.sort();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Answer { status, headers, body: String::from_utf8_lossy(&bytes).replace(path, "{p}") }
}

pub(crate) fn differ(cell: &str, what: &str, absent: &Answer, got: &Answer, failures: &mut Vec<String>) {
    if absent == got {
        return;
    }
    let headers = if absent.brief() == got.brief() {
        format!("\n    headers {:?} / {:?}", absent.headers, got.headers)
    } else {
        String::new()
    };
    failures.push(format!("{cell}, {what}:\n    absent {}\n    hidden {}{headers}", absent.brief(), got.brief()));
}

fn published(r: &Rig, path: &str) -> usize {
    r.exec.event_bus().subscribe(path, 0).0.len()
}

/// The stored row is as seeded and nothing was published for it.
pub(crate) fn untouched(r: &Rig, cell: &str, path: &str, row: &Attrs, failures: &mut Vec<String>) {
    let (same, events) = (r.stored(path) == *row, published(r, path));
    if !same || events != 0 {
        failures.push(format!("{cell}: at {path}: unchanged {same}, {events} events"));
    }
}

fn modes(channel: Channel) -> &'static [bool] {
    match channel {
        Channel::Put => &[false],
        // A compare-and-swap is not admitted under atomic invocation.
        Channel::SetAtIf | Channel::SetAtIfStale | Channel::SetAtIfBound => &[false],
        _ => &[false, true],
    }
}

static CELL: AtomicUsize = AtomicUsize::new(0);

/// Paths of one width, so `content-length` cannot differ by the path's.
pub(crate) fn leaves(root: &str) -> [String; 3] {
    let n = 1000 + CELL.fetch_add(1, Ordering::Relaxed);
    ["a", "o", "n"].map(|s| format!("{root}/c{n}{s}"))
}

// ---- a write over a cap by itself ---------------------------------------------------------------------

async fn over_a_cap(channels: &[Channel]) {
    let wasm = have_probe();
    let bob_name = name("bob");
    let bob = token(&bob_name);
    let edges = EVERY_CAP.map(|c| (c, c.over(&bob_name)));
    let mut failures = Vec::new();
    for b in backends() {
        for &channel in channels {
            if channel == Channel::SetAtIf && wasm.is_none() {
                continue;
            }
            for &atomic in modes(channel) {
                for above in EVERY_ABOVE {
                    let r = rig_on(b.store.clone(), atomic, None, None);
                    let (root, home) = (name("sz"), name("hm"));
                    let _scratch = (scratch(&b, &root), scratch(&b, &home));
                    deploy(&r, wasm.as_deref(), &root, &home).await;
                    above.seed(&r, &root);
                    for (cap, edge) in edges.into_iter().filter(|(c, _)| channel.reaches(*c)) {
                        for (over, n) in [(true, edge), (false, edge - 1)] {
                            let cell = format!(
                                "[{} atomic={atomic} {above:?}] {channel:?} {cap:?} {}",
                                b.name,
                                if over { "just over" } else { "control just under" }
                            );
                            let members = cap.members(n);
                            let [absent, owned, ownerless] = leaves(&root);
                            let at_owned = hidden(&r, &owned, above, true, &small());
                            let at_ownerless = hidden(&r, &ownerless, above, false, &small());

                            let free = send(&r, &bob, &home, channel, &absent, &members, false).await;
                            let as_expected = match (above, over) {
                                (Above::Private, _) => free.status == 404,
                                (_, true) => {
                                    free.status == 413
                                        && free.body.contains("object-too-large")
                                        && free.body.contains(cap.says())
                                }
                                (_, false) => free.ok(),
                            };
                            assert!(as_expected, "{cell}: the absent path answered {}", free.brief());
                            let stored = !r.stored(&absent).is_empty();
                            assert_eq!(stored, !over && above != Above::Private, "{cell}: the absent path");
                            if over {
                                assert_eq!(published(&r, &absent), 0, "{cell}: published at the absent path");
                            }

                            // Without a private ancestor a row with no owner is the writer's to take.
                            let mut rows = vec![("owned", &owned, &at_owned)];
                            if above == Above::Private {
                                rows.push(("ownerless", &ownerless, &at_ownerless));
                            }
                            for (what, path, row) in rows {
                                let got = send(&r, &bob, &home, channel, path, &members, false).await;
                                if !over && above != Above::Private {
                                    // Under the caps the absent path succeeds, and a hidden object does not.
                                    if got.status != 404 {
                                        failures.push(format!("{cell}, {what}: {}", got.brief()));
                                    }
                                } else {
                                    differ(&cell, what, &free, &got, &mut failures);
                                }
                                untouched(&r, &cell, path, row, &mut failures);
                            }
                        }
                    }
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_put_over_a_cap_is_answered_alike() {
    over_a_cap(&[Channel::Put]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bound_write_over_a_cap_is_answered_alike() {
    over_a_cap(&[Channel::Patch, Channel::Set]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_write_over_a_cap_is_answered_alike() {
    over_a_cap(&[Channel::SetAt, Channel::SetAtIf]).await;
}

// ---- the size of what is hidden -----------------------------------------------------------------------

/// A removed name stores nothing, so a PUT removing more names than the property cap allows is not over it.
#[tokio::test(flavor = "multi_thread")]
async fn removed_names_are_not_counted() {
    let bob = token(&name("bob"));
    let mut members: Attrs = (0..2048).map(|i| (format!("p{i}"), Value::Null)).collect();
    members.insert("k".to_string(), json!(1));
    let mut failures = Vec::new();
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None, None);
        let root = name("rm");
        let _scratch = scratch(&b, &root);
        let cell = format!("[{}]", b.name);
        let [absent, owned, _] = leaves(&root);
        let row = hidden(&r, &owned, Above::Nothing, true, &small());
        let free = send(&r, &bob, "", Channel::Put, &absent, &members, false).await;
        assert!(free.ok(), "{cell}: the absent path answered {}", free.brief());
        let got = send(&r, &bob, "", Channel::Put, &owned, &members, false).await;
        if got.status != 404 {
            failures.push(format!("{cell}: {}", got.brief()));
        }
        untouched(&r, &cell, &owned, &row, &mut failures);
    }
    report(failures);
}

/// A write under the caps alone that would pass one merged with the hidden content is answered as the same
/// write at a small hidden object, the absent path succeeding.
#[tokio::test(flavor = "multi_thread")]
async fn the_size_of_a_hidden_object_is_not_told() {
    let wasm = have_probe();
    let bob_name = name("bob");
    let bob = token(&bob_name);
    // Each at most one cap's edge short on its own, leaving the write under it.
    let near = EVERY_CAP.map(|c| {
        let edge = c.over(&bob_name);
        let (content, write) = match c {
            Cap::Properties => (c.members(edge - 1), Attrs::from([("k".to_string(), Value::from("x".repeat(64)))])),
            Cap::Bytes => (Attrs::from([("h".to_string(), Value::from("x".repeat(edge - 512)))]), c.members(1024)),
            // The estimate steps at powers of two, so the write is large enough to pass the edge with them.
            Cap::Parsed => (Attrs::from([("h".to_string(), records(edge - 16))]), c.members(4096)),
        };
        let mut merged = content.clone();
        merged.extend(write.clone());
        assert!(check_object_size_stamped(&merged, None, Some(&bob_name)).is_err(), "{c:?}: merged is over");
        assert!(check_object_size_stamped(&write, None, Some(&bob_name)).is_ok(), "{c:?}: the write is under");
        (c, content, write)
    });
    let channels = [Channel::Put, Channel::Patch, Channel::Set, Channel::SetAt, Channel::SetAtIf];
    let mut failures = Vec::new();
    for b in backends() {
        for channel in channels {
            if channel == Channel::SetAtIf && wasm.is_none() {
                continue;
            }
            for &atomic in modes(channel) {
                for above in [Above::Nothing, Above::Admits] {
                    let r = rig_on(b.store.clone(), atomic, None, None);
                    let (root, home) = (name("hs"), name("hm"));
                    let _scratch = (scratch(&b, &root), scratch(&b, &home));
                    deploy(&r, wasm.as_deref(), &root, &home).await;
                    above.seed(&r, &root);
                    for (cap, content, write) in &near {
                        let cell = format!("[{} atomic={atomic} {above:?}] {channel:?} near the {cap:?} cap", b.name);
                        let [absent, big, little] = leaves(&root);
                        let at_big = hidden(&r, &big, above, true, content);
                        hidden(&r, &little, above, true, &small());
                        let free = send(&r, &bob, &home, channel, &absent, write, false).await;
                        assert!(free.ok(), "{cell}: the absent path answered {}", free.brief());
                        let at_little = send(&r, &bob, &home, channel, &little, write, false).await;
                        assert_eq!(at_little.status, 404, "{cell}: a small hidden object");
                        let got = send(&r, &bob, &home, channel, &big, write, false).await;
                        differ(&cell, "large against small", &at_little, &got, &mut failures);
                        untouched(&r, &cell, &big, &at_big, &mut failures);
                    }
                }
            }
        }
    }
    report(failures);
}

// ---- which refusal comes first ------------------------------------------------------------------------

/// What else a write over a cap breaks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Also {
    IfMatch,
    /// `set-at-if` expecting a value where there is none.
    Expected,
    OwnerRows,
    ConnectorBirth,
    MountBirthPolicy,
}

pub(crate) struct Capped {
    pub(crate) b: Backend,
    pub(crate) store: Arc<dyn Store>,
    _dir: Option<tempfile::TempDir>,
    #[cfg(feature = "postgres")]
    _pg: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

/// One store per backend with these per-owner caps; `b` is its plain backend, for cleanup.
fn capped(objects: Option<u64>) -> Vec<Capped> {
    capped_with(objects, None)
}

/// [`capped`] with a storage cap too.
pub(crate) fn capped_with(objects: Option<u64>, storage: Option<u64>) -> Vec<Capped> {
    let mut out = Vec::new();
    // The capped PostgreSQL node's units are reserved with the plain backend's, never while holding them.
    #[cfg_attr(not(feature = "postgres"), allow(unused_variables, unused_mut))]
    let (plain, mut spare) = backends_with_spare(1);
    for b in plain {
        let dir = (b.name == "fs").then(|| tempfile::tempdir().expect("tempdir"));
        #[cfg(feature = "postgres")]
        let mut pg = None;
        let store: Arc<dyn Store> = match b.name {
            "mem" => Arc::new(MemStore::with_caps(objects, storage)),
            "fs" => {
                let path = dir.as_ref().expect("fs dir").path();
                Arc::new(FsStore::open_with_caps(path, objects, storage).expect("open FsStore"))
            }
            #[cfg(feature = "postgres")]
            _ => {
                let url = std::env::var("RESTACT_DATABASE_URL").expect("the postgres leg has a URL");
                pg = Some(crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner()));
                let budget = spare.take().expect("the reserved units");
                let backend = crate::pg::test_support::backend_in(budget, &url).expect("connect");
                Arc::new(crate::pg::PgStore::from_backend_with_caps(backend, objects, storage))
            }
            #[cfg(not(feature = "postgres"))]
            other => panic!("unknown backend {other}"),
        };
        out.push(Capped {
            b,
            store,
            _dir: dir,
            #[cfg(feature = "postgres")]
            _pg: pg,
        });
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_breaks_a_cap_and_something_else_is_answered_alike() {
    let wasm = have_probe();
    let cases = [
        (Also::IfMatch, None),
        (Also::Expected, None),
        (Also::OwnerRows, Some(3)),
        (Also::ConnectorBirth, None),
        (Also::MountBirthPolicy, None),
    ];
    let mut failures = Vec::new();
    for (also, objects) in cases {
        for c in capped(objects) {
            let channels: &[Channel] = match also {
                Also::IfMatch | Also::ConnectorBirth | Also::MountBirthPolicy => &[Channel::Put],
                Also::Expected => &[Channel::SetAtIfStale],
                _ => &[Channel::Put, Channel::Set, Channel::SetAt, Channel::SetAtIf],
            };
            for &channel in channels {
                if matches!(channel, Channel::SetAtIf | Channel::SetAtIfStale) && wasm.is_none() {
                    continue;
                }
                for &atomic in modes(channel) {
                    let bob_name = name("bob");
                    let bob = token(&bob_name);
                    let (root, home) = (name("or"), name("hm"));
                    let _scratch = (scratch(&c.b, &root), scratch(&c.b, &home));
                    let mount = format!("{root}/{{name}}");
                    let r = rig_on(
                        c.store.clone(),
                        atomic,
                        (also == Also::MountBirthPolicy).then_some(mount.as_str()),
                        (also == Also::ConnectorBirth).then_some(root.as_str()),
                    );
                    // Bob already owns the three rows filled here.
                    let fill = if also == Also::OwnerRows { 3 } else { 0 };
                    let _rows = (fill > 0).then(|| scratch(&c.b, &bob_name));
                    for i in 0..fill {
                        let row = Attrs::from([("$owner".to_string(), Value::from(bob_name.clone()))]);
                        r.st.store.put_attrs(&format!("{bob_name}/{i}"), &row).expect("fill the cap");
                    }
                    deploy(&r, wasm.as_deref(), &root, &home).await;
                    for cap in EVERY_CAP.into_iter().filter(|c| channel.reaches(*c)) {
                        let cell = format!("[{} atomic={atomic}] {channel:?} {cap:?} and {also:?}", c.b.name);
                        let mut members = cap.members(cap.over(&bob_name));
                        if also == Also::MountBirthPolicy {
                            members.insert("$policy".into(), json!({"read":["public"]}));
                        }
                        let [absent, owned, _] = leaves(&root);
                        let row = hidden(&r, &owned, Above::Nothing, true, &small());
                        let if_match = also == Also::IfMatch;
                        let free = send(&r, &bob, &home, channel, &absent, &members, if_match).await;
                        let got = send(&r, &bob, &home, channel, &owned, &members, if_match).await;
                        assert!(!free.ok(), "{cell}: the absent path answered {}", free.brief());
                        assert!(r.stored(&absent).is_empty(), "{cell}: stored at the absent path");
                        differ(&cell, "owned", &free, &got, &mut failures);
                        untouched(&r, &cell, &owned, &row, &mut failures);
                    }
                }
            }
        }
    }
    report(failures);
}

// ---- the object count ---------------------------------------------------------------------------------

const LIMIT: u64 = 3;

/// The writes of the bound object.
const BOUND_WRITES: [Channel; 6] = [
    Channel::Patch,
    Channel::Set,
    Channel::SetSubject,
    Channel::SetAtBound,
    Channel::SetSubjectAtBound,
    Channel::SetAtIfBound,
];

/// A caller who consents to `set-subject`.
pub(crate) fn consenting(who: &str) -> String {
    token_with(who, json!({ "scope": "identity:disclose" }))
}

/// Fills the caller's object count with `n` rows of their own.
fn fill(r: &Rig, who: &str, n: u64) {
    for i in 0..n {
        r.st.store.put_attrs(&format!("{who}/{i}"), &Attrs::from([mine(who)])).expect("fill the count");
    }
}

fn mine(who: &str) -> (String, Value) {
    ("$owner".to_string(), Value::from(who.to_string()))
}

/// A caller of their own, holding `held` objects, on a rig with every bound write deployed.
struct Limited {
    r: Rig,
    who: String,
    token: String,
    root: String,
    _scratch: [crate::tests::grants_tests::Scratch; 2],
}

async fn limited(c: &Capped, atomic: bool, wasm: Option<&[u8]>, held: u64) -> Limited {
    let r = rig_on(c.store.clone(), atomic, None, None);
    let (who, root, home) = (name("bob"), name("ct"), name("hm"));
    let scratches = [scratch(&c.b, &root), scratch(&c.b, &who)];
    deploy(&r, None, &root, &home).await;
    if let Some(w) = wasm {
        Verb::Guest(w).deploy_as(&r, &format!("{root}/{{id}}"), "run", spec(&r.owner)).await;
    }
    fill(&r, &who, held);
    Limited { token: consenting(&who), r, who, root, _scratch: scratches }
}

impl Limited {
    /// The channel's write of a small value to `path`, catching its refusal if `catch`.
    async fn write(&self, channel: Channel, path: &str, catch: bool) -> Answer {
        let members = Attrs::from([("k".to_string(), Value::from("v"))]);
        let (method, uri, ctype, mut body) = channel.request("", path, &members);
        if catch {
            let mut input: Value = serde_json::from_str(&body).expect("a JSON input");
            input["catch"] = Value::from(true);
            body = input.to_string();
        }
        answer(&self.r, &self.token, path, (method, &uri, ctype, body), false).await
    }
}

/// At the limit every bound write of a new object is `quota` at the call, hidden object or none.
#[tokio::test(flavor = "multi_thread")]
async fn a_bound_write_at_the_object_limit_is_answered_alike() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped(Some(LIMIT)) {
        for channel in BOUND_WRITES {
            if channel == Channel::SetAtIfBound && wasm.is_none() {
                continue;
            }
            for &atomic in modes(channel) {
                for above in [Above::Nothing, Above::Admits] {
                    let t = limited(&c, atomic, wasm.as_deref(), LIMIT).await;
                    above.seed(&t.r, &t.root);
                    let cell = format!("[{} atomic={atomic} {above:?}] {channel:?}", c.b.name);
                    let [absent, owned, _] = leaves(&t.root);
                    let row = hidden(&t.r, &owned, above, true, &small());
                    let free = t.write(channel, &absent, false).await;
                    assert!(free.status == 429 && free.body.contains("quota"), "{cell}: absent {}", free.brief());
                    let got = t.write(channel, &owned, false).await;
                    differ(&cell, "owned", &free, &got, &mut failures);
                    // The probe cannot catch its own refusal.
                    if channel != Channel::SetAtIfBound {
                        let free = t.write(channel, &absent, true).await;
                        assert_eq!(free.body, format!("{CAUGHT}quota"), "{cell}: absent, caught");
                        let got = t.write(channel, &owned, true).await;
                        differ(&cell, "caught at the call", &free, &got, &mut failures);
                    }
                    assert!(t.r.stored(&absent).is_empty(), "{cell}: stored at the absent path");
                    untouched(&t.r, &cell, &owned, &row, &mut failures);
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bound_write_below_the_object_limit_is_answered_as_before() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped(Some(LIMIT)) {
        for channel in BOUND_WRITES {
            if channel == Channel::SetAtIfBound && wasm.is_none() {
                continue;
            }
            for &atomic in modes(channel) {
                let t = limited(&c, atomic, wasm.as_deref(), LIMIT - 2).await;
                let cell = format!("[{} atomic={atomic}] {channel:?}", c.b.name);
                let [absent, owned, _] = leaves(&t.root);
                let row = hidden(&t.r, &owned, Above::Nothing, true, &small());
                let free = t.write(channel, &absent, false).await;
                assert!(free.ok() && !t.r.stored(&absent).is_empty(), "{cell}: absent {}", free.brief());
                let got = t.write(channel, &owned, false).await;
                if got.status != 404 {
                    failures.push(format!("{cell}: {}", got.brief()));
                }
                untouched(&t.r, &cell, &owned, &row, &mut failures);
            }
        }
    }
    report(failures);
}

/// A write over a size cap is that refusal even at the object limit.
#[tokio::test(flavor = "multi_thread")]
async fn size_is_refused_before_the_object_limit() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped(Some(LIMIT)) {
        for channel in [Channel::Patch, Channel::Set, Channel::SetAtBound, Channel::SetAtIfBound] {
            if channel == Channel::SetAtIfBound && wasm.is_none() {
                continue;
            }
            for &atomic in modes(channel) {
                let t = limited(&c, atomic, wasm.as_deref(), LIMIT).await;
                for cap in [Cap::Bytes, Cap::Parsed] {
                    let cell = format!("[{} atomic={atomic}] {channel:?} {cap:?}", c.b.name);
                    let members = cap.members(cap.over(&t.who));
                    let [absent, owned, _] = leaves(&t.root);
                    let row = hidden(&t.r, &owned, Above::Nothing, true, &small());
                    let free = send(&t.r, &t.token, "", channel, &absent, &members, false).await;
                    let sized = free.status == 413 && free.body.contains(cap.says());
                    assert!(sized, "{cell}: absent {}", free.brief());
                    let got = send(&t.r, &t.token, "", channel, &owned, &members, false).await;
                    differ(&cell, "owned", &free, &got, &mut failures);
                    untouched(&t.r, &cell, &owned, &row, &mut failures);
                }
            }
        }
    }
    report(failures);
}

/// The objects the frame has itself staged or made count at its bound `set`.
#[tokio::test(flavor = "multi_thread")]
async fn the_frames_own_creations_count_at_a_bound_set() {
    let mut failures = Vec::new();
    for c in capped(Some(LIMIT)) {
        for atomic in [false, true] {
            for catch in [false, true] {
                let cell = format!("[{} atomic={atomic} catch={catch}]", c.b.name);
                let mut answers = Vec::new();
                for stored in [false, true] {
                    // Two more creations fill the count.
                    let t = limited(&c, atomic, None, LIMIT - 2).await;
                    deploy_scripted(&t.r, &t.root, &name("hm"));
                    let [absent, owned, _] = leaves(&t.root);
                    let path = if stored { owned } else { absent };
                    let row = stored.then(|| hidden(&t.r, &path, Above::Nothing, true, &small()));
                    let others = [format!("{}/1", t.root), format!("{}/2", t.root)];
                    let mut ops: Vec<Value> =
                        others.iter().map(|p| json!({ "op": "set-at", "p": p, "n": "k", "v": 1 })).collect();
                    ops.push(json!({ "op": "set", "n": "k", "v": 1, "catch": catch }));
                    answers.push(run_ops(&t.r, &t.token, "", true, &path, &Value::Array(ops)).await);
                    match row {
                        Some(row) => untouched(&t.r, &cell, &path, &row, &mut failures),
                        None => assert!(t.r.stored(&path).is_empty(), "{cell}: stored at the absent path"),
                    }
                    for other in others {
                        // A caught refusal lets the staged creations commit; an uncaught one drops them.
                        assert_eq!(t.r.stored(&other).is_empty(), atomic && !catch, "{cell}: {other}");
                    }
                }
                let free = &answers[0];
                let as_expected = if catch {
                    free.body == format!("{CAUGHT}quota")
                } else {
                    free.status == 429 && free.body.contains("quota")
                };
                assert!(as_expected, "{cell}: absent {}", free.brief());
                differ(&cell, "owned", free, &answers[1], &mut failures);
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_quota_refusal_leaves_the_other_writes_to_commit() {
    let mut failures = Vec::new();
    for c in capped(Some(LIMIT)) {
        for atomic in [false, true] {
            let t = limited(&c, atomic, None, LIMIT).await;
            deploy_scripted(&t.r, &t.root, &name("hm"));
            let cell = format!("[{} atomic={atomic}]", c.b.name);
            let [absent, owned, _] = leaves(&t.root);
            let row = hidden(&t.r, &owned, Above::Nothing, true, &small());
            let mut answers = Vec::new();
            for (i, path) in [&absent, &owned].into_iter().enumerate() {
                let kept = format!("{}/{i}", t.who);
                let ops = json!([
                    { "op": "set", "n": "k", "v": 1, "catch": true },
                    { "op": "set-at", "p": kept, "n": "j", "v": "w" },
                ]);
                answers.push(run_ops(&t.r, &t.token, "", true, path, &ops).await);
                if t.r.stored(&kept).get("j") != Some(&Value::from("w")) {
                    failures.push(format!("{cell}: the other write did not commit at {kept}"));
                }
            }
            assert_eq!(answers[0].body, format!("{CAUGHT}quota"), "{cell}: absent {}", answers[0].brief());
            differ(&cell, "owned", &answers[0], &answers[1], &mut failures);
            assert!(t.r.stored(&absent).is_empty(), "{cell}: stored at the absent path");
            untouched(&t.r, &cell, &owned, &row, &mut failures);
        }
    }
    report(failures);
}

/// At the limit, a write of a stored object by a caller who may make it, or may read it, is not counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_of_a_stored_object_at_the_limit_is_unchanged() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped(Some(LIMIT)) {
        for channel in BOUND_WRITES {
            if channel == Channel::SetAtIfBound && wasm.is_none() {
                continue;
            }
            for &atomic in modes(channel) {
                // The third object is the caller's own, written below.
                let t = limited(&c, atomic, wasm.as_deref(), LIMIT - 1).await;
                let [theirs, open, readable] = leaves(&t.root);
                t.r.st.store.put_attrs(&theirs, &Attrs::from([mine(&t.who)])).expect("seed");
                for (path, policy) in
                    [(&open, OPEN_TO_WRITERS), (&readable, r#"{"read":["public"],"write":["owner"]}"#)]
                {
                    let row = Attrs::from([("$policy".to_string(), Value::from(policy)), owner(&t.r)]);
                    t.r.st.store.put_attrs(path, &row).expect("seed");
                }
                for (what, path) in [("the owner", &theirs), ("a writer", &open)] {
                    let cell = format!("[{} atomic={atomic}] {channel:?} by {what}", c.b.name);
                    let got = t.write(channel, path, false).await;
                    // A compare-and-swap is not open to a writer who cannot read the object.
                    if channel == Channel::SetAtIfBound && what == "a writer" {
                        assert_eq!(got.status, 412, "{cell}: {}", got.brief());
                    } else {
                        assert!(got.ok() && t.r.stored(path).contains_key("k"), "{cell}: {}", got.brief());
                    }
                    assert_eq!(t.r.fault.object_count_reads(), 0, "{cell}: the count was read");
                }
                let got = t.write(channel, &readable, false).await;
                if got.status != 403 {
                    failures.push(format!("[{} atomic={atomic}] {channel:?} by a reader: {}", c.b.name, got.brief()));
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_object_count_is_answered_alike() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped(Some(LIMIT)) {
        for channel in BOUND_WRITES {
            if channel == Channel::SetAtIfBound && wasm.is_none() {
                continue;
            }
            for &atomic in modes(channel) {
                let t = limited(&c, atomic, wasm.as_deref(), 0).await;
                let cell = format!("[{} atomic={atomic}] {channel:?}", c.b.name);
                let [absent, owned, _] = leaves(&t.root);
                let row = hidden(&t.r, &owned, Above::Nothing, true, &small());
                t.r.fault.fail_object_count();
                let free = t.write(channel, &absent, false).await;
                assert!(t.r.fault.object_count_reads() > 0, "{cell}: the fault did not fire");
                let unavailable = free.status == 503 && free.body.contains("unavailable");
                assert!(unavailable && t.r.stored(&absent).is_empty(), "{cell}: absent {}", free.brief());
                let got = t.write(channel, &owned, false).await;
                differ(&cell, "owned", &free, &got, &mut failures);
                untouched(&t.r, &cell, &owned, &row, &mut failures);
            }
        }
    }
    report(failures);
}

/// Another writer takes the last place between the `set` and its commit.
#[tokio::test(flavor = "multi_thread")]
async fn the_commit_still_refuses_when_the_last_place_is_taken() {
    for c in capped(Some(LIMIT)) {
        for atomic in [false, true] {
            let t = limited(&c, atomic, None, LIMIT - 1).await;
            let (store, who) = (t.r.st.store.clone(), t.who.clone());
            let race: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
                ctx.set_value("k", &json!("v"))?;
                store.put_attrs(&format!("{who}/late"), &Attrs::from([mine(&who)])).expect("the other write");
                Ok(b"held".to_vec())
            });
            t.r.exec.register_native_verb(&format!("{}/{{id}}:race", t.root), spec(&t.r.owner), race);
            let cell = format!("[{} atomic={atomic}]", c.b.name);
            let [path, ..] = leaves(&t.root);
            let uri = format!("/act/{path}:race");
            let got = answer(&t.r, &t.token, &path, ("POST", &uri, JSON, "{}".to_string()), false).await;
            assert!(!t.r.stored(&format!("{}/late", t.who)).is_empty(), "{cell}: the other write did not run");
            assert!(got.status == 429 && got.body.contains("quota"), "{cell}: {}", got.brief());
            assert!(t.r.stored(&path).is_empty(), "{cell}: stored");
        }
    }
}

// ---- a bound write named another way ------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_set_at_of_the_bound_object_over_a_cap_is_answered_alike() {
    over_a_cap(&[Channel::SetAtBound]).await;
}

/// The subject alone is under every cap, so the frame's earlier write brings `set-subject` over.
#[tokio::test(flavor = "multi_thread")]
async fn a_set_subject_over_a_cap_is_answered_alike() {
    let mut failures = Vec::new();
    for b in backends() {
        for op in ["set-subject", "set-subject-at"] {
            for atomic in [false, true] {
                // Long enough that the subject is what brings the write over, and the hidden row's own content is not.
                let who = format!("{}{}", name("bob"), "x".repeat(200));
                let bob = consenting(&who);
                let r = rig_on(b.store.clone(), atomic, None, None);
                let (root, home) = (name("su"), name("hm"));
                let _scratch = (scratch(&b, &root), scratch(&b, &home));
                deploy_scripted(&r, &root, &home);
                let cell = format!("[{} atomic={atomic}] {op}", b.name);
                // `k` alone fits; with the subject in `sec` it does not.
                let k = Cap::Bytes.over(&who) - 100;
                let alone = Cap::Bytes.members(k);
                assert!(check_object_size_stamped(&alone, None, Some(&who)).is_ok(), "{cell}: k alone");
                let sec = json!(who);
                assert!(check_object_size_stamped(&alone, Some(("sec", &sec)), Some(&who)).is_err(), "{cell}: both");
                let [absent, owned, _] = leaves(&root);
                let row = Attrs::from([("$policy".to_string(), Value::from(OPEN_TO_WRITERS)), owner(&r)]);
                r.st.store.put_attrs(&owned, &row).expect("seed");
                let ops = |path: &str| {
                    json!([
                        { "op": "set", "n": "k", "v": { "x": k } },
                        { "op": op, "p": path, "n": "sec" },
                    ])
                };
                let free = run_ops(&r, &bob, &home, true, &absent, &ops(&absent)).await;
                let sized = free.status == 413 && free.body.contains(Cap::Bytes.says());
                assert!(sized, "{cell}: absent {}", free.brief());
                let got = run_ops(&r, &bob, &home, true, &owned, &ops(&owned)).await;
                differ(&cell, "owned", &free, &got, &mut failures);
                untouched(&r, &cell, &owned, &row, &mut failures);
            }
        }
    }
    report(failures);
}

// ---- the frame's own values ---------------------------------------------------------------------------

/// Runs the input's `ops` in one frame; the first refusal is the answer, unless its op says `catch`.
fn scripted() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input: Value = serde_json::from_slice(ctx.input()).expect("input");
        let mut caught = Vec::new();
        for op in input["ops"].as_array().expect("ops") {
            let (n, p) = (op["n"].as_str().unwrap_or_default(), op["p"].as_str().unwrap_or_default());
            // `{"x": len}` stands for a string of `len` bytes, `{"r": len}` for `len` records.
            let v = match (op["v"]["x"].as_u64(), op["v"]["r"].as_u64()) {
                (Some(len), _) => Value::from("x".repeat(len as usize)),
                (_, Some(len)) => records(len as usize),
                _ => op["v"].clone(),
            };
            let done = match op["op"].as_str().expect("op") {
                "set" => ctx.set_value(n, &v),
                "set-at" => ctx.set_value_at(p, n, &v),
                "set-subject" => ctx.set_subject(n),
                "set-subject-at" => ctx.set_subject_at(p, n),
                "remove" => ctx.remove(n),
                "remove-at" => ctx.remove_at(p, n),
                "call" => ctx.compose(p, json!({ "ops": op["ops"] }).to_string().into_bytes()).map(|_| ()),
                other => panic!("unknown op {other}"),
            };
            match done {
                Err(e) if op["catch"] == true => caught.push(format!("{CAUGHT}{}", e.code)),
                done => done?,
            }
        }
        Ok(if caught.is_empty() { b"ok".to_vec() } else { caught.join(",").into_bytes() })
    })
}

/// Read by the owner alone, written by anyone.
const OPEN_TO_WRITERS: &str = r#"{"read":["owner"],"write":["public"],"delete":["owner"]}"#;

/// `{root}/{id}:ops`, with a property `sec` only the owner writes, and `{home}/{id}:ops`, which may call it.
fn deploy_scripted(r: &Rig, root: &str, home: &str) {
    let mut target = spec(&r.owner);
    target.data_properties = vec![PropertyDef {
        name: "sec".into(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Owner] },
    }];
    r.exec.register_native_verb(&format!("{root}/{{id}}:ops"), target, scripted());
    let mut caller = spec(&r.owner);
    caller.granted_compose = true;
    caller.allowed_calls = ["*:ops".to_string()].into_iter().collect();
    r.exec.register_native_verb(&format!("{home}/{{id}}:ops"), caller, scripted());
}

/// Runs `ops` as `who`, bound to `path` or from `{home}/z`.
async fn run_ops(r: &Rig, who: &str, home: &str, bound: bool, path: &str, ops: &Value) -> Answer {
    let uri = if bound { format!("/act/{path}:ops") } else { format!("/act/{home}/z:ops") };
    answer(r, who, path, ("POST", &uri, JSON, json!({ "ops": ops }).to_string()), false).await
}

/// The frame's writes of `k` (on itself, or on `path`) and then `sec`.
fn k_then_sec(bound: bool, path: &str, k: usize, removed: bool, sec: usize) -> Value {
    let (set, remove) = if bound { ("set", "remove") } else { ("set-at", "remove-at") };
    let mut ops = vec![json!({ "op": set, "p": path, "n": "k", "v": { "x": k } })];
    if removed {
        ops.push(json!({ "op": remove, "p": path, "n": "k" }));
    }
    ops.push(json!({ "op": set, "p": path, "n": "sec", "v": { "x": sec } }));
    Value::Array(ops)
}

/// A caller who may write `k` of an object they cannot read, but not `sec`: only what the frame writes is
/// sized, so the stored `k` never shows, and a `k` the frame removed again is not counted.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_frames_own_values_are_sized() {
    let bob = token(&name("bob"));
    // (cell, the frame's `k`, whether it removes it, `sec`, whether the frame alone is over the byte cap)
    let cells = [
        ("k small", 1, false, 100_000, false),
        ("k and sec over together", 900_000, false, 200_000, true),
        ("k removed again", 900_000, true, 200_000, false),
    ];
    let mut failures = Vec::new();
    for b in backends() {
        // A default-mode foreign write is stored at its call, so a frame is this test's matter only where
        // its writes are held: bound, or foreign in atomic mode.
        for (bound, atomic) in [(true, false), (true, true), (false, true)] {
            let r = rig_on(b.store.clone(), atomic, None, None);
            let (root, home) = (name("fr"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            deploy_scripted(&r, &root, &home);
            for (what, k, removed, sec, over) in cells {
                let cell = format!("[{} atomic={atomic} bound={bound}] {what}", b.name);
                let [absent, big, little] = leaves(&root);
                let seed = |path: &str, stored: usize| {
                    let row = Attrs::from([
                        ("k".to_string(), Value::from("x".repeat(stored))),
                        ("$policy".to_string(), Value::from(OPEN_TO_WRITERS)),
                        owner(&r),
                    ]);
                    r.st.store.put_attrs(path, &row).expect("seed");
                    row
                };
                let (at_big, at_little) = (seed(&big, 1_000_000), seed(&little, 1));
                let ops = |path: &str| k_then_sec(bound, path, k, removed, sec);
                let free = run_ops(&r, &bob, &home, bound, &absent, &ops(&absent)).await;
                let as_expected = if over { free.status == 413 } else { free.ok() };
                assert!(as_expected, "{cell}: the absent path answered {}", free.brief());
                let small_k = run_ops(&r, &bob, &home, bound, &little, &ops(&little)).await;
                let large_k = run_ops(&r, &bob, &home, bound, &big, &ops(&big)).await;
                differ(&cell, "large stored k against small", &small_k, &large_k, &mut failures);
                if over {
                    differ(&cell, "owned", &free, &small_k, &mut failures);
                } else if small_k.status == 413 || small_k.body.contains("object data is") {
                    failures.push(format!("{cell}: a size answer: {}", small_k.brief()));
                }
                untouched(&r, &cell, &big, &at_big, &mut failures);
                untouched(&r, &cell, &little, &at_little, &mut failures);
            }
        }
    }
    report(failures);
}

/// Writes the caller may make, then one they may not, together over the parsed-size or the property cap: the
/// refused write is sized with the admitted ones. The byte cap is in [`only_the_frames_own_values_are_sized`].
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_write_is_sized_with_the_admitted_ones() {
    let bob_name = name("bob");
    let bob = token(&bob_name);
    let parsed = Cap::Parsed.over(&bob_name);
    // At an absent path the object is stamped `$owner`, so this many names and `sec` are one over.
    let names = Cap::Properties.over(&bob_name) - 1;
    let cases = [
        (Cap::Parsed, vec![("k".to_string(), json!({ "r": parsed * 3 / 4 }))], json!({ "r": parsed / 2 })),
        (Cap::Properties, (0..names).map(|i| (format!("p{i}"), json!(1))).collect(), json!(1)),
    ];
    let mut failures = Vec::new();
    for b in backends() {
        for (bound, atomic) in [(true, false), (true, true), (false, true)] {
            let r = rig_on(b.store.clone(), atomic, None, None);
            let (root, home) = (name("aw"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            deploy_scripted(&r, &root, &home);
            // The policy stands above, so a hidden row stores its owner alone and has room for every name.
            let above = Attrs::from([
                ("$policy".to_string(), Value::from(OPEN_TO_WRITERS.replace('{', r#"{"inherit":true,"#))),
                owner(&r),
            ]);
            r.st.store.put_attrs(&root, &above).expect("seed the ancestor");
            for (cap, admitted, refused) in &cases {
                let cell = format!("[{} atomic={atomic} bound={bound}] {cap:?}", b.name);
                let set = if bound { "set" } else { "set-at" };
                let writes = |path: &str| -> Vec<Value> {
                    admitted.iter().map(|(n, v)| json!({ "op": set, "p": path, "n": n, "v": v })).collect()
                };
                let ops = |path: &str| {
                    let mut ops = writes(path);
                    ops.push(json!({ "op": set, "p": path, "n": "sec", "v": refused }));
                    Value::Array(ops)
                };
                let [absent, owned, control] = leaves(&root);
                let row = Attrs::from([owner(&r)]);
                for path in [&owned, &control] {
                    r.st.store.put_attrs(path, &row).expect("seed");
                }
                let got = run_ops(&r, &bob, &home, bound, &control, &Value::Array(writes(&control))).await;
                assert!(got.ok(), "{cell}: the first writes alone answered {}", got.brief());
                assert!(admitted.iter().all(|(n, _)| r.stored(&control).contains_key(n)), "{cell}: not stored");
                let free = run_ops(&r, &bob, &home, bound, &absent, &ops(&absent)).await;
                let as_expected = free.status == 413 && free.body.contains(cap.says());
                assert!(as_expected, "{cell}: the absent path answered {}", free.brief());
                assert!(r.stored(&absent).is_empty(), "{cell}: stored at the absent path");
                let got = run_ops(&r, &bob, &home, bound, &owned, &ops(&owned)).await;
                differ(&cell, "owned", &free, &got, &mut failures);
                untouched(&r, &cell, &owned, &row, &mut failures);
            }
        }
    }
    report(failures);
}

/// A verb composed by the caller's own, over a cap with a bound set.
#[tokio::test(flavor = "multi_thread")]
async fn a_composed_bound_write_over_a_cap_is_answered_alike() {
    let bob = token(&name("bob"));
    let mut failures = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let r = rig_on(b.store.clone(), atomic, None, None);
            let (root, home) = (name("cc"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            deploy_scripted(&r, &root, &home);
            let cell = format!("[{} atomic={atomic}]", b.name);
            let [absent, owned, _] = leaves(&root);
            let row = hidden(&r, &owned, Above::Nothing, true, &small());
            let ops = |path: &str| {
                let set = json!([{ "op": "set", "n": "k", "v": { "x": 2_000_000 } }]);
                json!([{ "op": "call", "p": format!("{path}:ops"), "ops": set }])
            };
            let free = run_ops(&r, &bob, &home, false, &absent, &ops(&absent)).await;
            assert_eq!(free.status, 413, "{cell}: the absent path answered {}", free.brief());
            let got = run_ops(&r, &bob, &home, false, &owned, &ops(&owned)).await;
            differ(&cell, "owned", &free, &got, &mut failures);
            untouched(&r, &cell, &owned, &row, &mut failures);
        }
    }
    report(failures);
}

// ---- binary writes ------------------------------------------------------------------------------------

/// A content type over the byte cap, on a verb's binary writes. [`binary`] has the data plane's.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_write_over_a_cap_is_answered_alike() {
    let Some(wasm) = have_probe() else { return };
    let bob = token(&name("bob"));
    let ctype = format!("text/plain;a={}", "x".repeat(1_200_000));
    let mut failures = Vec::new();
    for b in backends() {
        for (bound, atomic) in [(true, false), (true, true), (false, false), (false, true)] {
            let r = rig_on(b.store.clone(), atomic, None, None);
            let (root, home) = (name("bw"), name("hm"));
            let _scratch = (scratch(&b, &root), scratch(&b, &home));
            deploy(&r, Some(&wasm), &root, &home).await;
            Verb::Guest(&wasm).deploy_as(&r, &format!("{root}/{{id}}"), "run", spec(&r.owner)).await;
            let cell = format!("[{} atomic={atomic} bound={bound}]", b.name);
            let [absent, owned, _] = leaves(&root);
            let row = hidden(&r, &owned, Above::Nothing, true, &small());
            let mut got = Vec::new();
            for path in [&absent, &owned] {
                let (uri, body) = if bound {
                    (format!("/act/{path}:run"), format!("setbytes {ctype} hello"))
                } else {
                    (format!("/act/{home}/x:run"), format!("setbytesat {path} {ctype} hello"))
                };
                got.push(answer(&r, &bob, path, ("POST", &uri, "text/plain", body), false).await);
            }
            assert_eq!(got[0].status, 413, "{cell}: the absent path answered {}", got[0].brief());
            differ(&cell, "owned", &got[0], &got[1], &mut failures);
            untouched(&r, &cell, &owned, &row, &mut failures);
        }
    }
    report(failures);
}

/// A frame that writes `k`, then swaps the caller out of `editor`: the refused `set-bytes` is sized with `k`,
/// as a refused `set` is.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_write_is_sized_with_the_frames_own_values() {
    let Some(wasm) = have_probe() else { return };
    let bob_name = name("bob");
    let bob = token(&bob_name);
    let (big, small) = ("x".repeat(900_000), "x".repeat(200_000));
    let writes = [("set", format!("set j {small}")), ("set-bytes", format!("setbytes text/plain;a={small} hello"))];
    for b in backends() {
        let r = rig_on(b.store.clone(), false, None, None);
        let root = name("ed");
        let _scratch = scratch(&b, &root);
        Verb::Guest(&wasm).deploy_as(&r, &format!("{root}/{{id}}"), "run", spec(&r.owner)).await;
        for (what, write) in &writes {
            let cell = format!("[{}] {what}", b.name);
            let [path, ..] = leaves(&root);
            let policy = r#"{"read":["prop:editor"],"write":["prop:editor"],"delete":["owner"]}"#;
            let row = Attrs::from([
                ("$policy".to_string(), Value::from(policy)),
                ("editor".to_string(), Value::from(bob_name.clone())),
                owner(&r),
            ]);
            r.st.store.put_attrs(&path, &row).expect("seed");
            let body = format!("multi\nset k {big}\ncas {path} editor \"carol\" t:{bob_name}\n{write}");
            let got = answer(&r, &bob, &path, ("POST", &format!("/act/{path}:run"), "text/plain", body), false).await;
            assert!(got.body.contains("object-too-large"), "{cell}: {}", got.brief());
            assert_eq!(r.stored(&path).get("editor"), Some(&Value::from("carol")), "{cell}: the swap");
        }
    }
}

// ---- a mount birth --------------------------------------------------------------------------------------

/// A mount birth stamps `$policy` even where the write removes it, so it is counted: the sweep crosses the
/// property cap.
#[tokio::test(flavor = "multi_thread")]
async fn a_mount_policy_removal_at_the_property_cap_is_answered_alike() {
    let bob = token(&name("bob"));
    let mut failures = Vec::new();
    for b in backends() {
        let root = name("mn");
        let _scratch = scratch(&b, &root);
        let mount = format!("{root}/{{name}}");
        let r = rig_on(b.store.clone(), false, Some(&mount), None);
        let (mut admitted, mut too_large) = (0, 0);
        for n in 1018..=1025 {
            let cell = format!("[{}] {n} properties", b.name);
            let mut members = Cap::Properties.members(n);
            members.insert("$policy".into(), Value::Null);
            let [absent, owned, _] = leaves(&root);
            let row = hidden(&r, &owned, Above::Nothing, true, &small());
            let free = send(&r, &bob, "", Channel::Put, &absent, &members, false).await;
            let got = send(&r, &bob, "", Channel::Put, &owned, &members, false).await;
            if free.ok() {
                admitted += 1;
                if got.status != 404 {
                    failures.push(format!("{cell}: {}", got.brief()));
                }
            } else {
                too_large += usize::from(free.status == 413);
                differ(&cell, "owned", &free, &got, &mut failures);
            }
            untouched(&r, &cell, &owned, &row, &mut failures);
        }
        assert!(admitted > 0 && too_large > 0, "[{}] the sweep crosses the cap: {admitted} / {too_large}", b.name);
    }
    report(failures);
}
