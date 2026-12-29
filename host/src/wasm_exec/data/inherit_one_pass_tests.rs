//! Reading an object holds at most one ancestor record at a time, reads each ancestor once, and refuses
//! (`507` `memory-limit`) a read whose inherited values are too large to return together, without the
//! refusal ever depending on a value the caller may not read.
//!
//! The `pg_sf_` tests run the same cells over PostgreSQL.

use super::inherit_test_hooks::{self as hooks, LimitOverride};
use super::*;
use crate::policy::{PropAcl, Subject};
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::wasm_exec::http_isolation_tests::served;
use axum::body::Body;
use axum::http::{header, Request};
use serde_json::{json, Value};
use std::collections::hash_map::RandomState;
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::LazyLock;
use tower::ServiceExt;

/// The real bound on the parsed size of the values one read inherits.
const BOUND: usize = 32 << 20;
const DETAIL: &str = "the values this object inherits are too large to return together";
/// The key that signs this file's bearers, fresh per run.
static SIGNING_KEY: LazyLock<Vec<u8>> =
    LazyLock::new(|| (0..4).flat_map(|_| RandomState::new().build_hasher().finish().to_ne_bytes()).collect());
/// The overridden bound, and a value of which two fit under it and three do not.
const SMALL_BOUND: usize = 10_000;
const PART: usize = 4_000;
const NAMES: [&str; 3] = ["p", "q", "r"];
/// A day, so that the wall decides no cell here: they judge values, and one commit on a busy disk can take longer
/// than the default wall.
const WALL_MS: u64 = 86_400_000;

fn who(sub: &str) -> Principal {
    Principal { subject: Some(sub.into()), ..Default::default() }
}

fn bob() -> Principal {
    who("bob")
}

fn prop(name: &str, read: Subject, default: Option<Value>) -> PropertyDef {
    PropertyDef {
        name: name.to_string(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default,
        inherit: true,
        acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
    }
}

fn declaring_verb(props: &[PropertyDef]) -> DeployedVerb {
    DeployedVerb {
        call_owners: Default::default(),
        declared: Default::default(),
        owner_authored: false,
        code_writer: crate::registry::CodeWriter::NotOwner,
        anonymous_code: false,
        http: None,
        sha256: "deadbeef".into(),
        kind: VerbKind::Function,
        limits: Limits::default(),
        imports: vec![],
        allowed_calls: HashSet::new(),
        action_calls: Default::default(),
        policy: Policy::default_for("alice"),
        granted_compose: false,
        granted_data: true,
        granted_event: false,
        granted_llm: false,
        source_media_type: "application/wasm".into(),
        source_sha256: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: props.iter().cloned().map(Into::into).collect(),
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    }
}

struct Rig {
    exec: Arc<WasmtimeExecutor>,
    fs: Arc<FaultStore>,
    root: String,
    props: Vec<PropertyDef>,
    /// A second verb's declarations at the same depth; empty unless `declare_wider` ran.
    wider: Vec<PropertyDef>,
}

fn rig_with(store: Arc<dyn Store>, props: Vec<PropertyDef>, mount: bool) -> Rig {
    static N: AtomicUsize = AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos();
    // Unique per rig: the PostgreSQL cells share one database.
    let root = format!("iop{nanos:x}x{}", N.fetch_add(1, SeqCst));
    let fs = FaultStore::new(store);
    let dynamic: Arc<dyn Store> = fs.clone();
    let mut exec = WasmtimeExecutor::new(dynamic).expect("executor");
    exec.set_policy_inheritance(true);
    if mount {
        exec.set_secrets_mount_pattern(Some(format!("{root}/{{id}}")));
    }
    exec.ctx.registry.insert(&format!("{root}/"), "decl", declaring_verb(&props));
    Rig { exec: Arc::new(exec), fs, root, props, wider: Vec::new() }
}

fn rig(store: Arc<dyn Store>, read: Subject) -> Rig {
    rig_with(store, NAMES.iter().map(|n| prop(n, read.clone(), None)).collect(), false)
}

fn policy_json(marked: bool, read: &str) -> String {
    let mut rec = json!({ "read": [read], "write": ["owner"], "delete": ["owner"] });
    if marked {
        rec["inherit"] = Value::Bool(true);
    }
    rec.to_string()
}

/// A record with no `$policy` is `anonymous`'s, so anyone reads it: these cells are about the walk for values.
fn record(extra: &[(&str, &str)]) -> crate::store::Attrs {
    let owner = if extra.iter().any(|(k, _)| *k == "$policy") { "alice" } else { "anonymous" };
    let mut attrs = BTreeMap::from([("$owner".to_string(), Value::from(owner))]);
    attrs.extend(extra.iter().map(|(k, v)| (k.to_string(), Value::from(*v))));
    attrs
}

/// A string whose parsed size is about `bytes`.
fn part(bytes: usize) -> String {
    "x".repeat(bytes)
}

impl Rig {
    /// A second verb on `{id}`: the depth of the first one's `{root}`, which stays the more specific.
    fn declare_wider(&mut self, props: Vec<PropertyDef>) {
        self.exec.ctx.registry.insert("{id}/", "wider", declaring_verb(&props));
        self.wider = props;
    }

    /// The path of `segments` segments under this rig's root (1 is the root itself).
    fn at(&self, segments: usize) -> String {
        format!("{}{}", self.root, "/s".repeat(segments - 1))
    }

    fn put(&self, path: &str, extra: &[(&str, &str)]) {
        self.exec.ctx.store.put_attrs(path, &record(extra)).expect("seed");
    }

    /// A record alice owns, so she may write it, that anyone reads.
    fn put_owned(&self, path: &str, extra: &[(&str, &str)]) {
        let public = policy_json(false, "public");
        self.put(path, &[extra, &[("$policy", public.as_str())]].concat());
    }

    fn attrs(&self, path: &str) -> crate::store::Attrs {
        self.exec.ctx.store.get_attrs(path).expect("record")
    }

    fn read(&self, path: &str, principal: &Principal) -> Result<Option<crate::store::Attrs>, InvokeError> {
        self.exec.ctx.read_object_checked(path, principal)
    }

    fn get_at(&self, path: &str, name: &str, held: Held<'_>) -> Result<Option<Value>, InvokeError> {
        self.exec.ctx.object_get_at_checked(path, name, &bob(), held)
    }

    fn snapshot(&self, path: &str, principal: &Principal) -> Result<super::super::ObjData, InvokeError> {
        let dv = declaring_verb(&self.props);
        super::super::try_load_object_snapshot(&self.exec.ctx, path, path, &dv, principal)
    }

    /// `If-Match` against a tag that never matches: computing the current tag is what is under test.
    fn if_match(&self, path: &str, principal: &Principal) -> Result<(), InvokeError> {
        let pre = WritePrecondition::IfMatch("\"none\"".to_string());
        self.exec.ctx.check_write_precondition(path, principal, &self.attrs(path), &pre)
    }

    fn reads_of(&self, from: usize, path: &str) -> usize {
        self.fs.get_attrs_log()[from..].iter().filter(|p| *p == path).count()
    }
}

/// `at(1)`..`at(depth - 1)` each hold every property; `at(depth)` is the leaf.
fn holding_chain(store: Arc<dyn Store>, read: Subject, depth: usize) -> (Rig, String) {
    let r = rig(store, read);
    for i in 1..depth {
        r.put(&r.at(i), &[("p", "held"), ("q", "held"), ("r", "held")]);
    }
    let leaf = r.at(depth);
    r.put(&leaf, &[("note", "n")]);
    (r, leaf)
}

fn mem() -> Arc<dyn Store> {
    Arc::new(MemStore::new())
}

type Call = fn(&Rig, &str);

fn call_repr(r: &Rig, leaf: &str) {
    let got = r.exec.ctx.object_get_repr(leaf, &bob());
    assert!(matches!(got, crate::executors::ObjectRepr::Json(..)), "the leaf is readable");
}

fn call_read(r: &Rig, leaf: &str) {
    assert!(r.read(leaf, &bob()).expect("no fault").is_some());
}

fn call_if_match(r: &Rig, leaf: &str) {
    let got = r.if_match(leaf, &bob());
    assert!(matches!(got, Err(InvokeError::PreconditionFailed(_))), "got {got:?}");
}

fn call_snapshot(r: &Rig, leaf: &str) {
    r.snapshot(leaf, &bob()).expect("snapshot");
}

fn call_get_at(r: &Rig, leaf: &str) {
    r.get_at(leaf, "p", Held::NOTHING).expect("get-at");
}

fn call_access(r: &Rig, leaf: &str) {
    assert!(r.exec.ctx.object_access(leaf, &bob()).expect("no fault").is_some());
}

/// Ancestor records held by the memo now.
fn memo_records() -> usize {
    ANCESTOR_MEMO.with(|m| {
        let m = m.borrow();
        let mut seen = HashSet::new();
        for (_, entry) in m.iter().flat_map(|m| m.entries.values()) {
            if let Some(record) = &entry.record {
                seen.insert(std::rc::Rc::as_ptr(record));
            }
            if let Governance::Anchor(record) = &entry.governance {
                seen.insert(std::rc::Rc::as_ptr(record));
            }
        }
        seen.len()
    })
}

/// The most records live at any store read of `call`, by the memo and the gauge, and the reads sampled.
fn peak_live(r: &Rig, leaf: &str, call: Call) -> (usize, usize) {
    let (peak, sampled) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (p, n) = (peak.clone(), sampled.clone());
    hooks::reset();
    r.fs.on_each_get_attrs(Some(Arc::new(move || {
        p.fetch_max(memo_records().max(hooks::live()), SeqCst);
        n.fetch_add(1, SeqCst);
    })));
    call(r, leaf);
    r.fs.on_each_get_attrs(None);
    (peak.load(SeqCst).max(hooks::loaded_and_peak().1), sampled.load(SeqCst))
}

/// `loads` says the call returns inherited values, so the pass must have reported what it loaded.
fn assert_one_live(what: &str, store: &dyn Fn() -> Arc<dyn Store>, call: Call, loads: bool) {
    for depth in [16, 64] {
        let (r, leaf) = holding_chain(store(), Subject::Owner, depth);
        let (peak, sampled) = peak_live(&r, &leaf, call);
        assert!(sampled >= depth - 1, "{what}: only {sampled} reads sampled at depth {depth}");
        assert!(peak <= 1, "{what}: {peak} ancestor records live at depth {depth}");
        if loads {
            let (loaded, _) = hooks::loaded_and_peak();
            assert!(loaded >= depth - 1, "{what}: the pass reported {loaded} records at depth {depth}");
        }
    }
}

#[test]
fn a_get_holds_one_ancestor_record_at_a_time() {
    assert_one_live("GET and HEAD", &mem, call_repr, true);
}

#[test]
fn an_if_match_holds_one_ancestor_record_at_a_time() {
    assert_one_live("If-Match", &mem, call_if_match, true);
}

#[test]
fn a_bound_snapshot_holds_one_ancestor_record_at_a_time() {
    assert_one_live("bound snapshot", &mem, call_snapshot, true);
}

#[test]
fn a_facet_read_holds_one_ancestor_record_at_a_time() {
    assert_one_live("object read", &mem, call_read, true);
}

#[test]
fn an_access_report_holds_one_ancestor_record_at_a_time() {
    assert_one_live("?meta=access", &mem, call_access, false);
}

#[test]
fn a_get_at_holds_one_ancestor_record_at_a_time() {
    assert_one_live("get-at", &mem, call_get_at, true);
}

// ---- reads and parses ----

/// Every ancestor stores a `$policy` and every property, which refuses bob; `denied` closes the leaf too.
fn policied_chain(store: Arc<dyn Store>, depth: usize, denied: bool) -> (Rig, String) {
    let r = rig(store, Subject::Owner);
    for i in 1..depth {
        let policy = policy_json(false, "public");
        r.put(&r.at(i), &[("$policy", &policy), ("p", "held"), ("q", "held"), ("r", "held")]);
    }
    if denied {
        r.put(&r.at(1), &[("$policy", &policy_json(true, "owner"))]);
    }
    let leaf = r.at(depth);
    r.put(&leaf, &[("note", "n")]);
    (r, leaf)
}

fn one_read_and_parse_per_ancestor(store: &dyn Fn() -> Arc<dyn Store>) {
    const DEPTH: usize = 16;
    let calls: [(&str, Call); 4] = [
        ("read", |r, l| drop(r.read(l, &bob()))),
        ("repr", |r, l| drop(r.exec.ctx.object_get_repr(l, &bob()))),
        ("snapshot", call_snapshot),
        ("get-at", |r, l| drop(r.get_at(l, "p", Held::NOTHING))),
    ];
    let mut over = Vec::new();
    for denied in [false, true] {
        for (what, call) in calls {
            let (r, leaf) = policied_chain(store(), DEPTH, denied);
            let from = r.fs.get_attrs_log().len();
            let parses = crate::store::policy_parses::count();
            call(&r, &leaf);
            let parses = crate::store::policy_parses::count() - parses;
            let most = (1..DEPTH).map(|i| r.reads_of(from, &r.at(i))).max().unwrap_or(0);
            assert!(most >= 1 && parses >= 1, "{what}: the counters never fired");
            // The leaf has no `$policy`, so every parse is an ancestor's.
            if most > 1 || parses >= DEPTH {
                over.push(format!("{what} (denied: {denied}): {most} reads of one ancestor, {parses} parses"));
            }
        }
    }
    assert!(over.is_empty(), "{}", over.join("; "));
}

#[test]
fn each_ancestor_is_read_and_parsed_once() {
    one_read_and_parse_per_ancestor(&mem);
}

// ---- the bound ----

/// Three properties of `bytes` each, on three ancestors, all readable by everyone.
fn three_holders(store: Arc<dyn Store>, bytes: usize) -> (Rig, String) {
    let r = rig(store, Subject::Public);
    let v = part(bytes);
    for (i, name) in NAMES.iter().enumerate() {
        r.put_owned(&r.at(i + 1), &[(name, &v)]);
    }
    let leaf = r.at(4);
    r.put_owned(&leaf, &[("note", "n")]);
    (r, leaf)
}

fn assert_too_large<T>(what: &str, got: Result<T, InvokeError>) {
    let Err(e) = got else { panic!("{what}: served values past the bound") };
    let (status, code, _, retry) = served(e);
    assert_eq!((status, code.as_str(), retry), (507, "memory-limit", None), "{what}");
}

fn values_over_the_bound_are_refused(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (r, leaf) = three_holders(store(), PART);
    assert_too_large("GET", r.read(&leaf, &bob()));
    assert_too_large("If-Match", r.if_match(&leaf, &who("alice")));
    let loaded = r.snapshot(&leaf, &bob()).expect("a bound load is not refused");
    assert!(loaded.inherited.is_empty(), "nothing is seeded past the bound");
    let repr = r.exec.ctx.object_get_repr(&leaf, &bob());
    use crate::executors::ObjectRepr;
    assert!(
        !matches!(repr, ObjectRepr::Json(..) | ObjectRepr::Binary { .. } | ObjectRepr::Absent),
        "GET and HEAD answer the refusal, not the object or its absence"
    );
    // A conditional write stores nothing.
    let pre = crate::Preconditions::if_match_value("*");
    let before = r.attrs(&leaf);
    let new = BTreeMap::from([("note".to_string(), Value::from("changed"))]);
    assert_too_large("PUT with If-Match", r.exec.object_put(&leaf, &who("alice"), new, Some(pre)));
    assert_eq!(r.attrs(&leaf), before, "a refused conditional write stored something");
    // `If-None-Match: *` is decided by existence: no tag is computed, so it stays a 412.
    let create = Some(crate::Preconditions::create_only());
    let new = BTreeMap::from([("note".to_string(), Value::from("changed"))]);
    let got = r.exec.object_put(&leaf, &who("alice"), new, create);
    assert!(matches!(got, Err(InvokeError::PreconditionFailed(_))), "create over the bound: {got:?}");
    assert_eq!(r.attrs(&leaf), before, "a refused conditional write stored something");
    // One property alone cannot pass the bound, nor can a report that keeps no value.
    assert!(r.get_at(&leaf, "p", Held::NOTHING).expect("one value").is_some());
    assert!(r.exec.ctx.object_access(&leaf, &bob()).expect("access").is_some());

    // Two of the three fit.
    r.exec.ctx.store.put_attrs(&r.at(3), &record(&[])).expect("drop r");
    let got = r.read(&leaf, &bob()).expect("under the bound").expect("readable");
    assert_eq!(got.len(), 3, "note, p and q");
}

#[test]
fn inherited_values_over_the_bound_are_refused() {
    values_over_the_bound_are_refused(&mem);
}

/// A bound verb runs, and so does a composed child.
#[test]
fn a_verb_bound_to_an_object_over_the_bound_runs() {
    use crate::wasm_exec::NativeVerbSpec;
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (r, leaf) = three_holders(mem(), PART);
    let ran = Arc::new(AtomicBool::new(false));
    let public = Policy {
        owner: "alice".into(),
        read: vec![Subject::Public],
        execute: vec![Subject::Public],
        write: vec![Subject::Owner],
    };
    let mut spec = NativeVerbSpec::new(VerbKind::Function, public.clone());
    spec.limits.wall_clock_ms = WALL_MS;
    spec.granted_data = true;
    spec.data_properties = r.props.clone();
    let flag = ran.clone();
    r.exec.register_native_verb(
        &format!("{leaf}:child"),
        spec,
        Arc::new(move |_| {
            flag.store(true, SeqCst);
            Ok(Vec::new())
        }),
    );
    r.exec.invoke(&format!("{leaf}:child"), None, &bob(), Vec::new()).expect("bound verb");
    assert!(ran.swap(false, SeqCst), "the verb did not run");

    let mut spec = NativeVerbSpec::new(VerbKind::Function, public);
    spec.limits.wall_clock_ms = WALL_MS;
    // A composed child holds only what its caller holds (E-3).
    spec.granted_data = true;
    spec.granted_compose = true;
    let child = format!("{leaf}:child");
    spec.allowed_calls = HashSet::from([child.clone()]);
    let root = format!("{}:root", r.root);
    r.exec.register_native_verb(
        &root,
        spec,
        Arc::new(move |c| Ok(format!("{:?}", c.compose(&child, Vec::new())).into_bytes())),
    );
    let out = String::from_utf8(r.exec.invoke(&root, None, &bob(), Vec::new()).expect("root")).expect("utf8");
    assert!(out.starts_with("Ok(") && ran.load(SeqCst), "the composed child: {out}");
}

// ---- controls: the refusal depends only on what the caller may read ----

/// A caller the object refuses sees an absent object, whatever its ancestors hold.
fn a_denied_caller_sees_absence(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    for bytes in [PART, 10] {
        let r = rig(store(), Subject::Public);
        let v = part(bytes);
        r.put(&r.at(1), &[("$policy", &policy_json(true, "owner"))]);
        for (i, name) in NAMES.iter().enumerate() {
            // Self-governed and public, so the values are admitted before the gate is decided.
            r.put(&r.at(i + 2), &[("$policy", &policy_json(false, "public")), (name, &v)]);
        }
        let leaf = r.at(5);
        r.put(&leaf, &[("note", "n")]);
        assert!(r.read(&leaf, &bob()).expect("no error").is_none(), "{bytes}");
        let repr = r.exec.ctx.object_get_repr(&leaf, &bob());
        assert!(matches!(repr, crate::executors::ObjectRepr::Absent), "{bytes}");
        let tag = r.if_match(&leaf, &bob());
        assert!(matches!(tag, Err(InvokeError::PreconditionFailed(_))), "{bytes}: got {tag:?}");
    }
}

fn expect_values(r: &Rig, leaf: &str, value: &str, what: &str) {
    let got = r.read(leaf, &bob()).unwrap_or_else(|e| panic!("{what}: {e}")).expect("readable");
    for name in NAMES {
        assert_eq!(got.get(name), Some(&Value::from(value)), "{what}: {name}");
    }
}

/// Values on a holder the caller turns out to be refused never cause a refusal or lose a fallback.
fn hidden_values_over_the_bound_change_nothing(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let big = part(PART);
    let all = |v: &str, rest: &[(&str, &str)]| -> Vec<(String, String)> {
        NAMES
            .iter()
            .map(|n| (n.to_string(), v.to_string()))
            .chain(rest.iter().map(|(k, v)| (k.to_string(), v.to_string())))
            .collect()
    };
    let put = |r: &Rig, i: usize, f: Vec<(String, String)>| {
        let f: Vec<(&str, &str)> = f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        r.put(&r.at(i), &f);
    };
    let own = policy_json(false, "public");

    // The leaf's gate is decided at once; the nearest holder is refused by the anchor above it.
    let r = rig(store(), Subject::Public);
    r.put(&r.at(1), &[("$policy", &policy_json(true, "owner"))]);
    put(&r, 2, all("small", &[("$policy", &own)]));
    put(&r, 3, all(&big, &[]));
    let leaf = r.at(4);
    r.put(&leaf, &[("$policy", &own)]);
    expect_values(&r, &leaf, "small", "hidden holder over a fallback");

    // A lower anchor refuses its region; the values of a region above are still read.
    let r = rig(store(), Subject::Public);
    r.put(&r.at(1), &[("$policy", &policy_json(true, "public"))]);
    put(&r, 2, all("small", &[]));
    r.put(&r.at(3), &[("$policy", &policy_json(true, "owner"))]);
    put(&r, 4, all(&big, &[]));
    let leaf = r.at(5);
    r.put(&leaf, &[("$policy", &own)]);
    expect_values(&r, &leaf, "small", "refused region under a public one");

    // Large fallbacks that the verdict makes irrelevant.
    let r = rig(store(), Subject::Public);
    r.put(&r.at(1), &[("$policy", &policy_json(true, "public"))]);
    put(&r, 2, all(&big, &[("$policy", &own)]));
    put(&r, 3, all("small", &[]));
    let leaf = r.at(4);
    r.put(&leaf, &[("$policy", &own)]);
    expect_values(&r, &leaf, "small", "admitted nearer values over large fallbacks");
}

/// The object's gate and holders are never judged by a policy older than what they are read beside.
fn a_narrowed_anchor_judges_the_whole_read(store: &dyn Fn() -> Arc<dyn Store>) {
    let r = rig(store(), Subject::Public);
    r.put(&r.at(1), &[("$policy", &policy_json(true, "public"))]);
    r.put(&r.at(3), &[("p", "v"), ("q", "v")]);
    let leaf = r.at(4);
    r.put(&leaf, &[("$policy", &policy_json(false, "public"))]);
    let (anchor, inner) = (r.at(1), r.exec.ctx.store.clone());
    let narrowed = record(&[("$policy", &policy_json(true, "owner"))]);
    let fired = Arc::new(AtomicBool::new(false));
    let flag = fired.clone();
    r.fs.after_next_get_attrs(
        &r.at(3),
        Box::new(move || {
            inner.put_attrs(&anchor, &narrowed).expect("narrow");
            flag.store(true, SeqCst);
        }),
    );
    let got = r.read(&leaf, &bob()).expect("no fault").expect("readable");
    assert!(fired.load(SeqCst), "the holder was never read");
    assert_eq!(got.keys().cloned().collect::<Vec<_>>(), Vec::<String>::new());
}

/// Writes that read nothing back still work, and a local value recovers the object.
fn an_object_over_the_bound_stays_manageable(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (r, leaf) = three_holders(store(), PART);
    let alice = who("alice");
    assert!(r.exec.ctx.object_access(&leaf, &alice).expect("access").is_some());
    let own = BTreeMap::from([("p".to_string(), Value::from("mine"))]);
    r.exec.object_put(&leaf, &alice, own, None).expect("PUT without If-Match");
    let got = r.read(&leaf, &bob()).expect("recovered").expect("readable");
    assert_eq!(got.get("p"), Some(&Value::from("mine")));
    let (r, leaf) = three_holders(store(), PART);
    r.exec.object_delete(&leaf, &alice, CascadeMode::RefuseIfAnchored, None).expect("DELETE");
}

#[test]
fn a_denied_caller_sees_absence_over_and_under_the_bound() {
    a_denied_caller_sees_absence(&mem);
}

#[test]
fn hidden_values_over_the_bound_change_nothing_mem() {
    hidden_values_over_the_bound_change_nothing(&mem);
}

#[test]
fn a_narrowed_anchor_judges_the_whole_read_mem() {
    a_narrowed_anchor_judges_the_whole_read(&mem);
}

#[test]
fn an_object_over_the_bound_stays_manageable_mem() {
    an_object_over_the_bound_stays_manageable(&mem);
}

// ---- a hidden value of any size changes no answer ----

/// Bytes of each readable value beside the hidden ones: three fit under [`SMALL_BOUND`].
const READABLE: usize = 2_000;

/// `p` and `q` are public; `r` is read by the subject its object names.
fn hidden_props() -> Vec<PropertyDef> {
    vec![
        prop("p", Subject::Public, None),
        prop("q", Subject::Public, None),
        prop("r", Subject::Prop("reader".into()), None),
    ]
}

/// Readable values of `readable` bytes on a chain of seven, with room for a value bob cannot read on `at(3)`
/// (refused by the anchor above it), `at(5)` (by its own `$policy`) and `at(6)` (by the member's ACL).
struct Hidden {
    r: Rig,
    leaf: String,
    probe: String,
    marked_holder: bool,
}

impl Hidden {
    /// `leaf_policy` none leaves the leaf's gate to an anchor: `at(6)` when `marked_holder`, else `at(1)`.
    fn new(store: Arc<dyn Store>, readable: usize, leaf_policy: Option<String>, marked_holder: bool) -> Self {
        use crate::wasm_exec::NativeVerbSpec;
        let r = rig_with(store, hidden_props(), false);
        let public = policy_json(false, "public");
        let value = |name: &str| format!("seen-{name}{}", part(readable));
        r.put(&r.at(1), &[("$policy", &policy_json(true, "owner"))]);
        r.put(&r.at(2), &[("$policy", &public), ("p", &value("p")), ("r", &value("r")), ("reader", "bob")]);
        r.put(&r.at(4), &[("$policy", &public), ("q", &value("q"))]);
        let leaf = r.at(7);
        match &leaf_policy {
            Some(p) => r.put(&leaf, &[("$policy", p), ("note", "n")]),
            None => r.put(&leaf, &[("note", "n")]),
        }
        let probe = format!("{leaf}:probe");
        let policy = Policy {
            owner: "alice".into(),
            read: vec![Subject::Public],
            execute: vec![Subject::Public],
            write: vec![Subject::Owner],
        };
        let mut spec = NativeVerbSpec::new(VerbKind::Function, policy);
        spec.limits.wall_clock_ms = WALL_MS;
        spec.granted_data = true;
        spec.data_properties = r.props.clone();
        r.exec.register_native_verb(
            &probe,
            spec,
            Arc::new(|c| Ok(format!("{:?} {:?} {:?}", c.get("p"), c.get("q"), c.get("r")).into_bytes())),
        );
        let this = Hidden { r, leaf, probe, marked_holder };
        this.hide(None);
        this
    }

    fn hide(&self, bytes: Option<usize>) {
        let value = bytes.map(part);
        let own = |read: &str| policy_json(false, read);
        let marked = policy_json(true, "public");
        let at6 = if self.marked_holder { marked } else { own("public") };
        let rows = [
            (3, "p", vec![]),
            (5, "q", vec![("$policy", own("owner"))]),
            (6, "r", vec![("$policy", at6), ("reader", "nobody".into())]),
        ];
        for (at, name, mut fields) in rows {
            fields.extend(value.clone().map(|v| (name, v)));
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            self.r.put(&self.r.at(at), &fields);
        }
    }

    /// Everything `who` learns from the read surfaces behind GET and HEAD, `?meta=access`, get-at and a bound
    /// verb.
    fn answers(&self, who: &Principal) -> Vec<String> {
        use crate::executors::ObjectRepr;
        let (ctx, leaf) = (&self.r.exec.ctx, self.leaf.as_str());
        let repr = match ctx.object_get_repr(leaf, who) {
            ObjectRepr::Json(attrs, etag) => format!("{etag} {attrs:?}"),
            ObjectRepr::Absent => "absent".into(),
            ObjectRepr::Refused(e) => format!("refused {:?}", served(e)),
            ObjectRepr::Fault => "fault".into(),
            _ => "unexpected".into(),
        };
        let mut out = vec![repr, format!("{:?}", ctx.object_access(leaf, who).map_err(served))];
        for name in NAMES {
            out.push(format!("{:?}", ctx.object_get_at_checked(leaf, name, who, Held::NOTHING).map_err(served)));
        }
        let ran = self.r.exec.invoke(&self.probe, None, who, Vec::new());
        out.push(format!("{:?}", ran.map(String::from_utf8).map_err(served)));
        out
    }
}

/// The leaf arrangements: its own `$policy` admits bob only; an anchor above the hidden values refuses him; an
/// anchor below them admits him. With the callers asked of each, and whether bob sees the object.
fn hidden_arrangements() -> [(Option<String>, bool, &'static [&'static str], bool); 3] {
    [
        (Some(policy_json(false, "sub:bob")), false, &["bob", "carol"], true),
        (None, false, &["bob"], false),
        (None, true, &["bob"], true),
    ]
}

fn a_hidden_value_of_any_size_changes_no_answer(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    // Small, under the bound alone but past it beside the readable values, just under it, and over it.
    let sizes = [10, PART, SMALL_BOUND - 100, SMALL_BOUND + 100];
    for (leaf_policy, marked_holder, callers, admitted) in hidden_arrangements() {
        let h = Hidden::new(store(), READABLE, leaf_policy, marked_holder);
        for caller in callers {
            let caller = who(caller);
            let want = h.answers(&caller);
            let sees = admitted && caller.label() == "bob";
            assert_eq!(want[0].contains("seen-p"), sees, "{caller:?}: {}", want[0]);
            assert_eq!(want[0] == "absent", !sees, "{caller:?}: {}", want[0]);
            if sees {
                for (i, name) in [(2, "p"), (3, "q"), (4, "r")] {
                    assert!(want[i].contains(&format!("seen-{name}")), "get-at {name}: {}", want[i]);
                }
            }
            for bytes in sizes {
                h.hide(Some(bytes));
                let got = h.answers(&caller);
                assert_eq!(got, want, "{caller:?}: hidden values of {bytes} bytes");
            }
            h.hide(None);
        }
    }
}

#[test]
fn a_hidden_value_of_any_size_changes_no_answer_mem() {
    a_hidden_value_of_any_size_changes_no_answer(&mem);
}

/// The same at the real bound, over HTTP: status, headers and body.
#[tokio::test]
async fn a_hidden_value_of_any_size_changes_no_http_response() {
    const READ: usize = 4 << 20;
    const EDGE: usize = 512 << 10;
    for (leaf_policy, marked_holder, callers, admitted) in hidden_arrangements() {
        let h = Hidden::new(mem(), READ, leaf_policy, marked_holder);
        let state = crate::tests::http_tests::mk_state(h.r.exec.clone(), Some(SIGNING_KEY.clone()), Default::default());
        let uri = format!("/act/{}", h.leaf);
        let access = format!("{uri}?meta=access");
        let requests = [("GET", &uri), ("HEAD", &uri), ("GET", &access)];
        for caller in callers {
            let mut want = Vec::new();
            for (method, uri) in requests {
                want.push(send(&state, method, uri, caller, &[], "").await);
            }
            let status = if admitted && *caller == "bob" { 200 } else { 404 };
            assert_eq!(want.iter().map(|w| w.status).collect::<Vec<_>>(), [status; 3], "{caller}");
            // Small; under the bound alone but past it beside the readable values; over it.
            for bytes in [10, BOUND - EDGE, BOUND + EDGE] {
                h.hide(Some(bytes));
                for ((method, uri), want) in requests.into_iter().zip(&want) {
                    let got = send(&state, method, uri, caller, &[], "").await;
                    let what = format!("{caller} {method} {uri}: hidden values of {bytes} bytes");
                    assert_eq!((got.status, &got.headers), (want.status, &want.headers), "{what}");
                    assert!(got.body == want.body, "{what}: the body changed");
                }
            }
            h.hide(None);
        }
    }
}

// ---- telemetry ----

/// One `restact.policy` span per verdict: the leaf's own, a holder's own, and one for all an anchor or the
/// root's default decides.
#[test]
fn each_verdict_records_one_policy_span() {
    use crate::tests::spans_tests::{policy_decisions, policy_spans};
    let (layer, _guard) = crate::tests::spans_tests::install_capture();
    let (public, anchor) = (policy_json(false, "public"), policy_json(true, "public"));
    let closed = policy_json(true, "owner");
    // Per case: `$policy` on the root, on both holders and on the leaf; then allows and denies.
    let cases: [(&str, [Option<&str>; 3], usize, usize); 5] = [
        ("one anchor for the leaf and both holders", [Some(&anchor), None, None], 1, 0),
        ("the leaf's own and one anchor", [Some(&anchor), None, Some(&public)], 2, 0),
        ("the leaf's and each holder's own", [None, Some(&public), Some(&public)], 3, 0),
        ("the default for all", [None, None, None], 1, 0),
        ("an anchor that refuses", [Some(&closed), None, None], 0, 1),
    ];
    for (case, [root, holders, leaf_policy], allows, denies) in cases {
        let r = rig(mem(), Subject::Public);
        let leaf = r.at(4);
        let rows = [
            (r.at(1), root, "note"),
            (r.at(2), holders, "p"),
            (r.at(3), holders, "q"),
            (leaf.clone(), leaf_policy, "note"),
        ];
        for (path, policy, name) in rows {
            let mut fields = vec![(name, "v")];
            fields.extend(policy.map(|p| ("$policy", p)));
            r.put(&path, &fields);
        }
        let before = (policy_spans(&layer).len(), policy_decisions(&layer, "allow"), policy_decisions(&layer, "deny"));
        r.read(&leaf, &bob()).expect("no fault");
        let after = (policy_spans(&layer).len(), policy_decisions(&layer, "allow"), policy_decisions(&layer, "deny"));
        let got = (after.0 - before.0, after.1 - before.1, after.2 - before.2);
        assert_eq!(got, (allows + denies, allows, denies), "{case}");
    }
}

// ---- used defaults ----

fn used_defaults_count(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let defaults = |read: Subject| -> Vec<PropertyDef> {
        NAMES.iter().map(|n| prop(n, read.clone(), Some(Value::from(part(PART))))).collect()
    };
    let make = |read: Subject, leaf_policy: Option<String>| {
        let r = rig_with(store(), defaults(read), false);
        let leaf = r.at(2);
        match leaf_policy {
            Some(p) => r.put(&leaf, &[("$policy", &p)]),
            None => r.put(&leaf, &[("note", "n")]),
        }
        (r, leaf)
    };
    let (r, leaf) = make(Subject::Public, None);
    assert_too_large("used defaults", r.read(&leaf, &bob()));
    let (r, leaf) = make(Subject::Owner, None);
    let got = r.read(&leaf, &bob()).expect("denied defaults are not counted").expect("readable");
    assert_eq!(got.keys().collect::<Vec<_>>(), ["note"]);
    let (r, leaf) = make(Subject::Public, Some(policy_json(false, "owner")));
    assert!(r.read(&leaf, &bob()).expect("a denied object is absent").is_none());

    // An admitted ancestor value takes the default's place; a refused holder falls back to it.
    let r = rig_with(store(), vec![prop("p", Subject::Prop("reader".into()), Some(Value::from("default")))], false);
    let leaf = r.at(2);
    r.put(&leaf, &[("note", "n"), ("reader", "bob")]);
    for (reader, want) in [("bob", "held"), ("nobody", "default")] {
        r.put(&r.at(1), &[("p", "held"), ("reader", reader)]);
        let got = r.read(&leaf, &bob()).expect("no fault").expect("readable");
        assert_eq!(got.get("p"), Some(&Value::from(want)), "{reader}");
    }

    // A leaf with no `reader` refuses the default there: it is neither returned nor counted.
    let large = Value::from(part(SMALL_BOUND));
    let r = rig_with(store(), vec![prop("p", Subject::Prop("reader".into()), Some(large))], false);
    let leaf = r.at(2);
    r.put(&leaf, &[("note", "n")]);
    for (reader, want) in [("bob", Some("held")), ("nobody", None)] {
        r.put(&r.at(1), &[("p", "held"), ("reader", reader)]);
        let got = r.read(&leaf, &bob()).expect("a refused default is not counted").expect("readable");
        assert_eq!(got.get("p"), want.map(Value::from).as_ref(), "{reader}");
    }
}

#[test]
fn used_defaults_count_toward_the_bound() {
    used_defaults_count(&mem);
}

// ---- the real bound, over HTTP ----

struct Wire {
    status: u16,
    headers: Vec<(String, String)>,
    retry_after: Option<String>,
    body: String,
}

async fn send(
    state: &Arc<crate::app_state::AppState>,
    method: &str,
    uri: &str,
    sub: &str,
    extra: &[(&str, &str)],
    body: &str,
) -> Wire {
    let tok = crate::auth::mint_hs256(&json!({"sub": sub, "exp": 9_999_999_999u64}), &SIGNING_KEY);
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"));
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    let req = req.body(Body::from(body.to_string())).expect("request");
    let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status().as_u16();
    let retry_after = resp.headers().get("retry-after").map(|v| v.to_str().unwrap_or("?").to_string());
    let headers = resp
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Wire { status, headers, retry_after, body: String::from_utf8_lossy(&body).into_owned() }
}

#[tokio::test]
async fn the_bound_is_32_mib_and_the_refusal_names_no_object() {
    const NEAR: usize = 512 << 10;
    for (total, over) in [(BOUND - NEAR, false), (BOUND + NEAR, true)] {
        let (r, leaf) = three_holders(mem(), total / 3);
        let state = crate::tests::http_tests::with_mcp_enabled(crate::tests::http_tests::mk_state(
            r.exec.clone(),
            Some(SIGNING_KEY.clone()),
            Default::default(),
        ));
        let uri = format!("/act/{leaf}");
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "get_object", "arguments": {"path": leaf}}});
        let mcp = [
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("mcp-protocol-version", "2025-11-25"),
        ];
        let got = send(&state, "GET", &uri, "bob", &[], "").await;
        let facet = send(&state, "POST", "/mcp", "bob", &mcp, &call.to_string()).await;
        let head = |w: &Wire| w.body[..w.body.len().min(300)].to_string();
        if !over {
            assert_eq!(got.status, 200, "{total} bytes fit: {}", head(&got));
            assert!(facet.body.contains("\"isError\":false"), "facet under the bound: {}", head(&facet));
            continue;
        }
        let refused = |what: &str, w: &Wire| {
            assert_eq!(w.status, 507, "{what}: {}", head(w));
            assert_eq!(w.retry_after, None, "{what}");
        };
        refused("GET", &got);
        let problem: Value = serde_json::from_str(&got.body).expect("problem");
        assert_eq!((&problem["restact_code"], &problem["detail"]), (&json!("memory-limit"), &json!(DETAIL)));
        assert!(facet.body.contains("memory-limit") && facet.body.contains(DETAIL), "facet: {}", head(&facet));
        refused("HEAD", &send(&state, "HEAD", &uri, "bob", &[], "").await);
        let before = r.attrs(&leaf);
        let headers = [("content-type", "application/json"), ("if-match", "*")];
        refused("PUT", &send(&state, "PUT", &uri, "alice", &headers, r#"{"note":"changed"}"#).await);
        assert_eq!(r.attrs(&leaf), before, "a refused conditional write stored something");
    }
}

/// Any one ancestor's value fits, however large.
#[test]
fn one_large_ancestor_value_is_returned() {
    let r = rig(mem(), Subject::Public);
    r.put(&r.at(1), &[("p", &part(20 << 20))]);
    let leaf = r.at(2);
    r.put(&leaf, &[("note", "n")]);
    assert!(r.read(&leaf, &bob()).expect("fits").expect("readable").contains_key("p"));
}

// ---- the totals behind the two verdicts ----

/// The rows are (segments, fields); the last is the leaf.
fn seeded(store: Arc<dyn Store>, rows: &[&[(&str, &str)]]) -> (Rig, String) {
    let r = rig(store, Subject::Public);
    for (i, fields) in rows.iter().enumerate() {
        r.put(&r.at(i + 1), fields);
    }
    let leaf = r.at(rows.len());
    (r, leaf)
}

fn read_values(r: &Rig, leaf: &str) -> crate::store::Attrs {
    r.read(leaf, &bob()).expect("under the bound").expect("readable")
}

/// A value the anchor's verdict does not touch counts with the fallbacks that verdict brings in.
fn a_settled_value_counts_beside_a_fallback(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (own, closed) = (policy_json(false, "public"), policy_json(true, "owner"));
    for (size, over) in [(10, false), (6_000, true)] {
        let v = part(size);
        let (r, leaf) = seeded(
            store(),
            &[
                &[("$policy", &closed)],
                &[("$policy", &own), ("q", &v)],
                &[("q", "u")],
                &[("$policy", &own), ("p", &v)],
                &[("$policy", &own)],
            ],
        );
        if over {
            assert_too_large("settled and fallback", r.read(&leaf, &bob()));
        } else {
            let got = read_values(&r, &leaf);
            assert_eq!(got.get("q"), Some(&Value::from(v.as_str())), "the fallback is used");
            assert_eq!(got.get("p"), Some(&Value::from(v.as_str())));
        }
    }
}

/// What an admitting anchor settles stays counted when a region above it is refused.
fn an_admitted_region_counts_under_a_refused_one(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (own, open, closed) = (policy_json(false, "public"), policy_json(true, "public"), policy_json(true, "owner"));
    let v = part(6_000);
    let (r, leaf) = seeded(
        store(),
        &[
            &[("$policy", &closed)],
            &[("$policy", &own), ("q", &v)],
            &[("q", "u")],
            &[("$policy", &open)],
            &[("p", &v)],
            &[("$policy", &own)],
        ],
    );
    assert_too_large("admitted then refused", r.read(&leaf, &bob()));
}

/// A fallback the admitting anchor drops counts for nothing afterwards.
fn a_dropped_fallback_is_not_counted(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (own, open, closed) = (policy_json(false, "public"), policy_json(true, "public"), policy_json(true, "owner"));
    let v = part(6_000);
    let (r, leaf) = seeded(
        store(),
        &[
            &[("$policy", &closed)],
            &[("$policy", &own), ("r", &v)],
            &[("q", "u")],
            &[("$policy", &open)],
            &[("$policy", &own), ("p", &v)],
            &[("p", "near")],
            &[("$policy", &own)],
        ],
    );
    let got = read_values(&r, &leaf);
    assert_eq!(got.get("p"), Some(&Value::from("near")));
    assert_eq!(got.get("r"), Some(&Value::from(v.as_str())));
    assert!(!got.contains_key("q"), "the refused region supplies nothing");
}

/// Of two farther holders admitted by their own `$policy`, the nearer one stands in for a refused value.
fn the_nearer_fallback_wins(store: &dyn Fn() -> Arc<dyn Store>) {
    let (own, closed) = (policy_json(false, "public"), policy_json(true, "owner"));
    let (r, leaf) = seeded(
        store(),
        &[
            &[("$policy", &closed)],
            &[("$policy", &own), ("p", "farther")],
            &[("$policy", &own), ("p", "nearer")],
            &[("p", "hidden")],
            &[("$policy", &own)],
        ],
    );
    assert_eq!(read_values(&r, &leaf).get("p"), Some(&Value::from("nearer")));
}

/// Values on holders the reader is refused take none of the room of a farther value they may read.
fn refused_holders_leave_room_for_a_farther_value(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let v = part(6_000);
    let (mut r, leaf) = seeded(
        store(),
        &[&[("q", &v)], &[("$owner", "carol"), ("r", &v)], &[("$owner", "carol"), ("p", &v)], &[("note", "n")]],
    );
    Arc::get_mut(&mut r.exec).expect("sole owner").set_policy_inheritance(false);
    let got = read_values(&r, &leaf);
    assert_eq!(got.get("q"), Some(&Value::from(v.as_str())), "the value anyone reads");
    assert!(!got.contains_key("p") && !got.contains_key("r"), "carol's values are not shown");
}

/// A read whose values fit is served when one comes from the nearest holder and one from a farther holder.
fn a_near_value_beside_a_farther_one_is_served(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let own = policy_json(false, "public");
    let (big, small) = (part(9_900), part(200));
    let (r, leaf) = seeded(
        store(),
        &[
            &[("$policy", &own), ("p", &small), ("q", &big)],
            &[("$owner", "carol"), ("p", &big)],
            &[("$owner", "bob"), ("q", &small)],
            &[("$policy", &own)],
        ],
    );
    let got = read_values(&r, &leaf);
    assert_eq!(got.get("p"), Some(&Value::from(small.as_str())), "the farther value");
    assert_eq!(got.get("q"), Some(&Value::from(small.as_str())), "the nearest value");
}

/// What a read holds of farther holders while nearer ones are undecided stays within a few times the bound.
fn values_of_farther_holders_are_held_within_the_bound(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let names: Vec<String> = (0..29).map(|i| format!("n{i:02}")).collect();
    let props = names.iter().map(|n| prop(n, Subject::Public, None)).collect();
    let r = rig_with(store(), props, false);
    let v = part(6_000);
    for (i, name) in names.iter().enumerate() {
        r.put(&r.at(i + 1), &[("$owner", "bob"), (name, &v)]);
    }
    let mut near = vec![("$owner", "carol")];
    near.extend(names.iter().map(|n| (n.as_str(), "x")));
    r.put(&r.at(30), &near);
    let leaf = r.at(31);
    r.put(&leaf, &[("$policy", &policy_json(false, "public"))]);
    hooks::reset();
    assert_too_large("farther values", r.read(&leaf, &bob()));
    let kept = hooks::kept_peak();
    // One bound for each way the pending verdict can go.
    assert!(kept > 0 && kept <= 6 * SMALL_BOUND, "{kept} bytes held at once");
}

#[test]
fn refused_holders_leave_room_for_a_farther_value_mem() {
    refused_holders_leave_room_for_a_farther_value(&mem);
}

#[test]
fn a_near_value_beside_a_farther_one_is_served_mem() {
    a_near_value_beside_a_farther_one_is_served(&mem);
}

#[test]
fn values_of_farther_holders_are_held_within_the_bound_mem() {
    values_of_farther_holders_are_held_within_the_bound(&mem);
}

fn verdict_totals(store: &dyn Fn() -> Arc<dyn Store>) {
    refused_holders_leave_room_for_a_farther_value(store);
    a_near_value_beside_a_farther_one_is_served(store);
    values_of_farther_holders_are_held_within_the_bound(store);
    a_settled_value_counts_beside_a_fallback(store);
    an_admitted_region_counts_under_a_refused_one(store);
    a_dropped_fallback_is_not_counted(store);
    the_nearer_fallback_wins(store);
}

// ---- surfaces that are never refused ----

/// A shape names members and a listing returns every value, so neither has a bound.
fn shape_and_listings_are_never_too_large(store: &dyn Fn() -> Arc<dyn Store>) {
    use crate::page_token::TokenPlane;
    let _bound = LimitOverride::set(SMALL_BOUND);
    // `Owner` makes the ordered listing place each row by what the caller reads on it.
    for read in [Subject::Public, Subject::Owner] {
        let caller = who(if read == Subject::Public { "bob" } else { "alice" });
        let r = rig(store(), read);
        let v = part(PART);
        for (i, name) in NAMES.iter().enumerate() {
            r.put_owned(&r.at(i + 1), &[(name, &v)]);
        }
        let leaf = r.at(4);
        r.put_owned(&leaf, &[("note", "n")]);
        assert_too_large("control: the object itself", r.read(&leaf, &caller));

        let shape = r.exec.ctx.object_shape_checked(&leaf, &caller).expect("shape");
        assert!(NAMES.iter().all(|n| shape.properties.iter().any(|p| p == n)), "shape names");
        let parent = r.exec.ctx.object_shape_checked(&r.at(3), &caller).expect("parent shape");
        assert!(parent.children.contains(&leaf), "the child is listed");

        let prefix = format!("{}/", r.root);
        for order_by in [None, Some("p")] {
            let (rows, _) = r
                .exec
                .ctx
                .query_objects(TokenPlane::Listing, &prefix, order_by, false, None, 10, None, &caller)
                .expect("listing");
            let row = rows.iter().find(|row| row.path == leaf).expect("the leaf is listed");
            for name in NAMES {
                assert_eq!(row.readable.get(name), Some(&Value::from(v.as_str())), "listed {name} by {order_by:?}");
            }
        }
    }
}

// ---- a bound verb ----

type Answer = Result<String, (u16, String, String, Option<String>)>;

/// Registers a data-granted native verb anyone may execute.
fn register(
    r: &Rig,
    route: &str,
    kind: VerbKind,
    runs_as_owner: bool,
    handler: impl Fn(&mut crate::wasm_exec::NativeCtx) -> String + Send + Sync + 'static,
) {
    let policy = Policy {
        owner: "alice".into(),
        read: vec![Subject::Public],
        execute: vec![Subject::Public],
        write: vec![Subject::Owner],
    };
    let mut spec = crate::wasm_exec::NativeVerbSpec::new(kind, policy);
    spec.limits.wall_clock_ms = WALL_MS;
    spec.granted_data = true;
    spec.data_properties = r.props.clone();
    spec.runs_as_owner = runs_as_owner;
    r.exec.register_native_verb(route, spec, Arc::new(move |c| Ok(handler(c).into_bytes())));
}

fn answer(r: &Rig, route: &str, caller: &str) -> Answer {
    let got = r.exec.invoke(route, None, &who(caller), Vec::new());
    got.map(|b| String::from_utf8(b).expect("utf8")).map_err(served)
}

/// A value's first letter and length, so a failure never prints the value.
fn summary(v: Option<Value>) -> String {
    match v.as_ref().and_then(Value::as_str) {
        Some(s) => format!("{}{}", &s[..1], s.len()),
        None => "none".into(),
    }
}

fn get_all(c: &mut crate::wasm_exec::NativeCtx) -> String {
    let got = NAMES.map(|n| match c.get_value(n) {
        Ok(v) => summary(v),
        Err(e) => e.code,
    });
    got.join(" ")
}

/// A value of `PART` bytes that names its property.
fn named(name: &str) -> String {
    format!("{name}{}", part(PART))
}

/// Three readable values that together pass [`SMALL_BOUND`] on three ancestors of the leaf `at(4)`.
fn named_holders(store: Arc<dyn Store>) -> (Rig, String) {
    let r = rig(store, Subject::Public);
    for (i, name) in NAMES.iter().enumerate() {
        r.put(&r.at(i + 1), &[(name, &named(name))]);
    }
    let leaf = r.at(4);
    r.put_owned(&leaf, &[("note", "n")]);
    (r, leaf)
}

/// A caller who may not read the object gets one answer, whether the object exists or what it stores.
fn a_denied_caller_gets_one_answer_from_a_bound_verb(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    // Any two of the values pass the bound.
    let v = part(6_000);
    for (gets, want) in [(false, "ran"), (true, "none none none")] {
        let mut answers = Vec::new();
        let ran = Arc::new(AtomicUsize::new(0));
        for state in [None, Some(None), Some(Some("p"))] {
            let r = rig(store(), Subject::Public);
            for (i, name) in NAMES.iter().enumerate() {
                r.put(&r.at(i + 1), &[(name, &v)]);
            }
            let leaf = r.at(4);
            if let Some(stored) = state {
                let closed = policy_json(false, "owner");
                let mut fields = vec![("$policy", closed.as_str())];
                fields.extend(stored.map(|n| (n, "stored")));
                r.put(&leaf, &fields);
                assert_too_large("control: the owner's read", r.read(&leaf, &who("alice")));
                assert!(r.read(&leaf, &bob()).expect("a denied object is absent").is_none());
            }
            let flag = ran.clone();
            let route = format!("{leaf}:probe");
            register(&r, &route, VerbKind::Function, false, move |c| {
                flag.fetch_add(1, SeqCst);
                if gets {
                    get_all(c)
                } else {
                    "ran".into()
                }
            });
            answers.push(answer(&r, &route, "bob"));
        }
        let want: Answer = Ok(want.into());
        assert_eq!(answers, vec![want; 3], "absent, unreadable, unreadable and storing a name (gets: {gets})");
        assert_eq!(ran.load(SeqCst), 3, "the verb ran");
    }
}

/// A `runs_as=owner` verb reads the owner's value beside one the caller wrote: the caller's answer is the same
/// at every size.
fn an_owner_switched_verb_answers_alike_at_any_size(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    const OTHER: usize = 6_000;
    // Each value fits alone; the pair crosses the bound near 4000 bytes beside `OTHER`.
    const SIZES: [usize; 13] = [10, 1_000, 3_800, 3_900, 3_950, 3_980, 4_000, 4_020, 4_050, 4_100, 6_000, 8_000, 9_900];
    let props = vec![prop("p", Subject::Owner, None), prop("q", Subject::Public, None)];
    let r = rig_with(store(), props, false);
    let leaf = r.at(3);
    r.put_owned(&leaf, &[("note", "n")]);
    let read = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = read.clone();
    let route = format!("{leaf}:probe");
    register(&r, &route, VerbKind::Function, true, move |c| {
        let got = ["p", "q"].map(|n| {
            let v = c.get_value(n).ok().flatten();
            v.as_ref().and_then(Value::as_str).map(str::len)
        });
        seen.lock().expect("lock").push(got);
        "ran".into()
    });
    for size in SIZES {
        for (owned, written) in [(size, OTHER), (OTHER, size)] {
            r.put_owned(&r.at(1), &[("p", &part(owned))]);
            r.put_owned(&r.at(2), &[("$owner", "bob"), ("q", &part(written))]);
            let hidden = r.get_at(&r.at(1), "p", Held::NOTHING).expect("no fault");
            assert!(hidden.is_none(), "control: the caller may not read the owner's value");
            let got = answer(&r, &route, "bob");
            assert_eq!(got, Ok("ran".into()), "owner's value {owned} bytes, caller's {written}");
            let last = read.lock().expect("lock").pop();
            assert_eq!(last, Some([Some(owned), Some(written)]), "what the verb read");
        }
    }
}

/// A declaring verb over the bound runs, and each `get` returns its value, a repeated one included.
fn a_declaring_verb_over_the_bound_reads_each_value(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (r, leaf) = named_holders(store());
    let route = format!("{leaf}:probe");
    register(&r, &route, VerbKind::Function, false, |c| format!("{} {}", get_all(c), get_all(c)));
    let once = "p4001 q4001 r4001";
    assert_eq!(answer(&r, &route, "bob"), Ok(format!("{once} {once}")));
}

/// One inherited value past the bound on its own is still what a bound verb's `get` returns.
fn a_value_past_the_bound_alone_is_returned_to_a_bound_verb(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let big = part(SMALL_BOUND + 1);
    for (runs_as_owner, read) in [(false, Subject::Public), (true, Subject::Owner)] {
        let r = rig(store(), read);
        r.put_owned(&r.at(1), &[("p", &big)]);
        let leaf = r.at(3);
        r.put_owned(&leaf, &[("note", "n")]);
        let route = format!("{leaf}:probe");
        register(&r, &route, VerbKind::Function, runs_as_owner, |c| match c.get_value("p") {
            Ok(v) => summary(v),
            Err(e) => e.code,
        });
        let want = summary(Some(Value::from(big.as_str())));
        assert_eq!(answer(&r, &route, "bob"), Ok(want), "runs_as_owner: {runs_as_owner}");
    }
}

/// A name no ancestor supplies is remembered, so asking again does not walk for it again.
fn a_missing_name_is_walked_for_once(store: &dyn Fn() -> Arc<dyn Store>) {
    let r = rig(store(), Subject::Public);
    r.put(&r.at(1), &[("p", "held")]);
    let leaf = r.at(4);
    r.put(&leaf, &[("note", "n")]);
    let mut st = bound_frame(&r, &leaf, &[]);
    let [first, second] = [1, 2].map(|round| {
        let from = r.fs.get_attrs_log().len();
        let got = st.get_value("q".into()).expect("get");
        assert_eq!(got, None, "nothing holds q, round {round}");
        r.fs.get_attrs_log().len() - from
    });
    assert!(second < first, "the second get read {second} records, the first {first}");
}

/// A caller the bound object's own gate refuses gets no value, and no ancestor is read for one.
#[test]
fn a_refused_bound_get_reads_no_ancestor() {
    for (read, want) in [("public", Some(Value::from("held"))), ("owner", None)] {
        let r = rig(Arc::new(MemStore::new()), Subject::Public);
        r.put(&r.at(1), &[("p", "held")]);
        let leaf = r.at(3);
        r.put(&leaf, &[("$policy", &policy_json(false, read))]);
        let mut st = bound_frame(&r, &leaf, &[]);
        let from = r.fs.get_attrs_log().len();
        assert_eq!(st.get_value("p".into()).expect("get"), want, "leaf readable by {read}");
        let log = r.fs.get_attrs_log()[from..].to_vec();
        assert_eq!(log.contains(&r.at(1)), want.is_some(), "leaf readable by {read}: {log:?}");
    }
}

/// A child that `shape` lists for an inherited value alone puts the value's holder in the read set.
#[test]
fn shape_records_the_holder_a_listed_child_depends_on() {
    for (read, listed) in [(Subject::Public, true), (Subject::Owner, false)] {
        let r = rig(Arc::new(MemStore::new()), read);
        r.put(&r.at(1), &[("p", "held")]);
        // `at(2)` stores nothing, so only its child can need the holder.
        r.put(&r.at(3), &[]);
        let ctx = Arc::new(crate::request::RequestContext::new("GET", Vec::new()));
        let shape = crate::request::with_request(ctx.clone(), || {
            r.exec.ctx.object_shape_checked_until(&r.at(2), &bob(), None).expect("shape")
        });
        assert_eq!(shape.children, if listed { vec![r.at(3)] } else { vec![] }, "listed: {listed}");
        let (paths, _) = ctx.read_paths();
        assert_eq!(paths.contains(&r.at(1)), listed, "listed: {listed}, read set {paths:?}");
    }
}

/// A value too large to keep takes none of the room later values are kept in.
fn a_value_not_kept_takes_no_room(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (big, small) = (part(SMALL_BOUND + 1), part(PART));
    let r = rig(store(), Subject::Public);
    r.put(&r.at(1), &[("p", &big)]);
    r.put(&r.at(2), &[("q", &small)]);
    let leaf = r.at(3);
    r.put(&leaf, &[("note", "n")]);
    let mut st = bound_frame(&r, &leaf, &[]);
    for (name, value) in [("p", &big), ("q", &small)] {
        let got = st.get_value(name.into()).expect("get");
        assert!(got == Some(Value::from(value.as_str())), "get {name}: {}", summary(got));
    }
    assert_eq!(kept(&st).0, ["q"], "the small value is kept");
}

/// A frame of bob's bound to `leaf`, loaded for a verb declaring `declared`.
fn bound_frame(r: &Rig, leaf: &str, declared: &[PropertyDef]) -> super::super::HostState {
    let mut st = super::super::store_read_fault_tests::frame(&r.exec, "bob");
    let dv = declaring_verb(declared);
    let data = super::super::try_load_object_snapshot(&r.exec.ctx, leaf, leaf, &dv, &bob()).expect("a bound load");
    st.data = Some(data);
    st
}

/// The inherited values a frame keeps: their names and parsed size.
fn kept(st: &super::super::HostState) -> (Vec<String>, usize) {
    let inherited = &st.data.as_ref().expect("bound").inherited;
    let bytes = inherited.values().map(|(_, v)| crate::strict_json::parsed_size(v)).sum();
    (inherited.keys().cloned().collect(), bytes)
}

/// Gets every name twice, checking the value and that the frame never keeps more than `bound`.
fn get_twice_within(st: &mut super::super::HostState, bound: usize, what: &str) {
    for round in 0..2 {
        for name in NAMES {
            let got = st.get_value(name.into()).expect("get");
            assert!(got == Some(Value::from(named(name))), "{what}: get {name}, round {round}: {}", summary(got));
            let (names, bytes) = kept(st);
            assert!(bytes <= bound, "{what}: {names:?} kept, {bytes} of {bound} bytes, after get {name}");
        }
    }
}

/// Values kept for repeated gets stop at the bound per frame, declared or not; one past it is still returned.
fn kept_values_stop_at_the_bound(store: &dyn Fn() -> Arc<dyn Store>) {
    let size = crate::strict_json::parsed_size(&Value::from(named("p")));
    for (bound, fit) in [(2 * size, 2), (2 * size - 1, 1)] {
        let _bound = LimitOverride::set(bound);
        for declared in [false, true] {
            let what = format!("bound {bound}, declared: {declared}");
            let (r, leaf) = named_holders(store());
            let mut st = bound_frame(&r, &leaf, if declared { &r.props } else { &[] });
            assert_eq!(kept(&st).0, Vec::<String>::new(), "{what}: nothing is seeded past the bound");
            get_twice_within(&mut st, bound, &what);
            assert_eq!(kept(&st).0.len(), fit, "{what}: what fits is kept, a value just at the bound included");
        }
    }

    // Values seeded at the load count toward what later gets may keep.
    let bound = 2 * size;
    let _bound = LimitOverride::set(bound);
    let (r, leaf) = named_holders(store());
    let mut st = bound_frame(&r, &leaf, &r.props[..2]);
    assert_eq!(kept(&st), (vec!["p".to_string(), "q".to_string()], bound), "the declared pair is seeded");
    get_twice_within(&mut st, bound, "beside seeded values");
}

/// What a write to another object forgets no longer counts against what a frame keeps.
#[test]
fn forgotten_values_free_their_room() {
    let size = crate::strict_json::parsed_size(&Value::from(named("p")));
    let _bound = LimitOverride::set(2 * size);
    let (r, leaf) = named_holders(mem());
    let mut st = bound_frame(&r, &leaf, &[]);
    get_twice_within(&mut st, 2 * size, "before");
    st.forget_inherited();
    get_twice_within(&mut st, 2 * size, "after");
    assert_eq!(kept(&st).0.len(), 2, "kept again");
}

/// After the verb's own write, removal or delete, `get` answers as it does under the bound.
fn writes_and_delete_read_alike_over_the_bound(store: &dyn Fn() -> Arc<dyn Store>) {
    let run = |bound: Option<usize>| -> Answer {
        let _bound = bound.map(LimitOverride::set);
        let (r, leaf) = named_holders(store());
        register(&r, &format!("{}/{{id}}/{{id}}/{{id}}:w", r.root), VerbKind::Action, false, |c| {
            let done = |r: Result<(), InvocationError>| r.err().map_or_else(|| "ok".to_string(), |e| e.code);
            let mut out = vec![get_all(c)];
            out.push(format!("set {}: {}", done(c.set("p", "own")), get_all(c)));
            out.push(format!("remove {}: {}", done(c.remove("p")), get_all(c)));
            out.push(format!("remove unset {}: {}", done(c.remove("q")), get_all(c)));
            out.push(format!("delete {}: {}", done(c.delete()), get_all(c)));
            out.join("; ")
        });
        answer(&r, &format!("{leaf}:w"), "alice")
    };
    let under = run(None);
    let text = under.as_ref().expect("the verb runs under the bound");
    assert!(text.starts_with("p4001 q4001 r4001; set ok: o3 ") && text.contains("delete ok"), "{text}");
    assert_eq!(run(Some(SMALL_BOUND)), under);
}

fn bound_verb_cells(store: &dyn Fn() -> Arc<dyn Store>) {
    a_denied_caller_gets_one_answer_from_a_bound_verb(store);
    an_owner_switched_verb_answers_alike_at_any_size(store);
    a_declaring_verb_over_the_bound_reads_each_value(store);
    kept_values_stop_at_the_bound(store);
    writes_and_delete_read_alike_over_the_bound(store);
    a_value_past_the_bound_alone_is_returned_to_a_bound_verb(store);
    a_missing_name_is_walked_for_once(store);
    a_value_not_kept_takes_no_room(store);
}

#[test]
fn a_denied_caller_gets_one_answer_from_a_bound_verb_mem() {
    a_denied_caller_gets_one_answer_from_a_bound_verb(&mem);
}

#[test]
fn an_owner_switched_verb_answers_alike_at_any_size_mem() {
    an_owner_switched_verb_answers_alike_at_any_size(&mem);
}

#[test]
fn a_declaring_verb_over_the_bound_reads_each_value_mem() {
    a_declaring_verb_over_the_bound_reads_each_value(&mem);
}

#[test]
fn kept_values_stop_at_the_bound_mem() {
    kept_values_stop_at_the_bound(&mem);
}

#[test]
fn writes_and_delete_read_alike_over_the_bound_mem() {
    writes_and_delete_read_alike_over_the_bound(&mem);
}

#[test]
fn a_value_past_the_bound_alone_is_returned_to_a_bound_verb_mem() {
    a_value_past_the_bound_alone_is_returned_to_a_bound_verb(&mem);
}

#[test]
fn a_missing_name_is_walked_for_once_mem() {
    a_missing_name_is_walked_for_once(&mem);
}

#[test]
fn a_value_not_kept_takes_no_room_mem() {
    a_value_not_kept_takes_no_room(&mem);
}

#[test]
fn the_totals_behind_the_two_verdicts_mem() {
    verdict_totals(&mem);
}

#[test]
fn shape_and_listings_are_never_too_large_mem() {
    shape_and_listings_are_never_too_large(&mem);
}

#[test]
fn the_pass_over_the_filesystem_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"));
    let store = move || fs.clone();
    values_over_the_bound_are_refused(&store);
    used_defaults_count(&store);
    guards(&store);
}

#[test]
fn bound_verbs_over_the_filesystem_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"));
    bound_verb_cells(&move || fs.clone());
}

/// The cells that hold before the pass and must keep holding.
fn guards(store: &dyn Fn() -> Arc<dyn Store>) {
    a_denied_caller_sees_absence(store);
    hidden_values_over_the_bound_change_nothing(store);
    a_narrowed_anchor_judges_the_whole_read(store);
    an_object_over_the_bound_stays_manageable(store);
    a_hidden_value_of_any_size_changes_no_answer(store);
    verdict_totals(store);
    shape_and_listings_are_never_too_large(store);
}

// ---- a secret reference's own lists ----

const LISTS: [&str; 2] = ["connectors", "verifiers"];

/// Declares both lists and `label`, each inherited and with a declared default.
fn list_props() -> Vec<PropertyDef> {
    ["connectors", "verifiers", "label"].map(|n| prop(n, Subject::Public, Some(Value::from("default")))).to_vec()
}

/// What every read surface shows bob of the member `name` of `leaf`.
fn surfaces(r: &Rig, leaf: &str, name: &'static str) -> Vec<(&'static str, Option<Value>)> {
    use crate::executors::ObjectRepr;
    use crate::page_token::TokenPlane;
    let ctx = &r.exec.ctx;
    let ObjectRepr::Json(repr, _) = ctx.object_get_repr(leaf, &bob()) else { panic!("the object is readable") };
    let prefix = format!("{}/", r.root);
    let (rows, _) =
        ctx.query_objects(TokenPlane::Listing, &prefix, Some(name), false, None, 10, None, &bob()).expect("listing");
    let row = rows.into_iter().find(|row| row.path == leaf).expect("listed");
    let bound = |declared: &[PropertyDef]| bound_frame(r, leaf, declared).get_value(name.into()).expect("get");
    vec![
        ("GET", repr.get(name).cloned()),
        ("host read", r.read(leaf, &bob()).expect("read").expect("readable").get(name).cloned()),
        ("listing", row.readable.get(name).cloned()),
        ("get-at", r.get_at(leaf, name, Held::NOTHING).expect("get-at")),
        ("bound get, declared by its verb", bound(&r.props)),
        ("bound get, declared by another verb", bound(&[])),
    ]
}

/// A secret reference shows the lists it stores and no other; anything else inherits and defaults as before.
fn a_reference_shows_only_the_lists_it_stores(store: &dyn Fn() -> Arc<dyn Store>) {
    for held in [None, Some("held")] {
        for mount in [true, false] {
            let r = rig_with(store(), list_props(), mount);
            let above: Vec<_> =
                held.iter().flat_map(|v| ["connectors", "verifiers", "label"].map(|n| (n, *v))).collect();
            r.put(&r.at(1), &above);
            let leaf = r.at(2);
            r.put(&leaf, &[("note", "n")]);
            let elsewhere = Some(Value::from(held.unwrap_or("default")));
            let walked = reference(&r, &leaf, &bob(), Held::NOTHING).expect("walk");
            for name in ["connectors", "verifiers", "label"] {
                let want = if mount && LISTS.contains(&name) { None } else { elsewhere.clone() };
                for (surface, got) in surfaces(&r, &leaf, name) {
                    assert_eq!(got, want, "{surface} of {name}, under the mount {mount}, above {held:?}");
                }
                assert_eq!(walked.get(name).map(|w| w.1.clone()), want, "the walk, {name}, under the mount {mount}");
            }
            let shape = r.exec.ctx.object_shape_checked(&leaf, &bob()).expect("shape");
            let shown = shape.properties.iter().filter(|p| LISTS.contains(&p.as_str())).count();
            assert_eq!(shown, if mount { 0 } else { 2 }, "shape, under the mount {mount}: {:?}", shape.properties);

            // The collection returns only what a mask names, so its count and its filter are checked by themselves.
            let mask = BTreeSet::from(["connectors", "verifiers", "label"].map(String::from));
            let listed = |filter: Option<(&str, &str)>| {
                let prefix = format!("{}/", r.root);
                let page = r.exec.ctx.list_page(&prefix, filter, &mask, 10, None, &bob(), None);
                page.expect("listing").0.into_iter().find(|row| row.path == leaf)
            };
            let row = listed(None).expect("listed");
            let members = r.read(&leaf, &bob()).expect("read").expect("readable").len();
            assert_eq!(row.members, Some(members), "the count, under the mount {mount}, above {held:?}");
            for name in ["connectors", "verifiers", "label"] {
                let want = if mount && LISTS.contains(&name) { None } else { elsewhere.clone() };
                assert_eq!(row.values.get(name), want.as_ref(), "masked {name}, under the mount {mount}");
                let found = listed(Some((name, held.unwrap_or("default")))).is_some();
                assert_eq!(found, want.is_some(), "filter on {name}, under the mount {mount}, above {held:?}");
            }

            // The stored value shows, an empty list included.
            r.put(&leaf, &[("connectors", "[]"), ("verifiers", "own")]);
            for (name, want) in [("connectors", "[]"), ("verifiers", "own")] {
                for (surface, got) in surfaces(&r, &leaf, name) {
                    assert_eq!(got, Some(Value::from(want)), "{surface} of a stored {name}, under the mount {mount}");
                }
            }
        }
    }
}

/// The lists cost a reference neither an ancestor read nor the bound on inherited values.
fn a_references_lists_are_not_looked_for_elsewhere(store: &dyn Fn() -> Arc<dyn Store>) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let r = rig_with(store(), list_props()[..2].to_vec(), true);
    let big = part(SMALL_BOUND + 1);
    r.put(&r.at(1), &[("connectors", &big), ("verifiers", &big)]);
    let leaf = r.at(2);
    r.put(&leaf, &[("$policy", &policy_json(false, "public")), ("note", "n")]);
    let from = r.fs.get_attrs_log().len();
    let got = r.read(&leaf, &bob()).expect("nothing inherited is counted").expect("readable");
    assert!(LISTS.iter().all(|n| !got.contains_key(*n)), "no list: {:?}", got.keys());
    assert_eq!(r.reads_of(from, &r.at(1)), 0, "the ancestor is not read for them");
}

/// A list declared `shared` is verb state, not the reference's: no read of the reference returns it.
fn a_shared_list_is_not_read_through_a_reference(store: &dyn Fn() -> Arc<dyn Store>) {
    for mount in [true, false] {
        let props =
            list_props().into_iter().map(|p| PropertyDef { scope: PropScope::Shared, inherit: false, ..p }).collect();
        let r = rig_with(store(), props, mount);
        let leaf = r.at(2);
        r.put(&leaf, &[("note", "n")]);
        let rule = r.exec.ctx.registry.resolve_property(&leaf, "connectors").expect("declared");
        let def_path = rule.shared_path().expect("shared").to_string();
        let state = ["connectors", "verifiers", "label"].map(|n| (n.to_string(), Value::from("shared")));
        r.fs.put_attrs(&format!("@shared/{def_path}"), &BTreeMap::from(state)).expect("shared state");
        for name in ["connectors", "verifiers", "label"] {
            let want = (!mount || !LISTS.contains(&name)).then(|| Value::from("shared"));
            let at = r.get_at(&leaf, name, Held::NOTHING).expect("get-at");
            assert_eq!(at, want, "get-at of {name}, under the mount {mount}");
            let bound = bound_frame(&r, &leaf, &[]).get_value(name.into()).expect("get");
            assert_eq!(bound, want, "another verb's bound get of {name}, under the mount {mount}");
            // A verb on the declaration's own path pattern loads the same shared map.
            let sibling = declaring_verb(&[PropertyDef {
                scope: PropScope::Shared,
                inherit: false,
                ..prop("count", Subject::Public, None)
            }]);
            let data = super::super::try_load_object_snapshot(&r.exec.ctx, &leaf, &def_path, &sibling, &bob());
            let mut st = super::super::store_read_fault_tests::frame(&r.exec, "bob");
            st.data = Some(data.expect("a bound load"));
            let got = st.get_value(name.into()).expect("get");
            assert_eq!(got, want, "a sibling verb's bound get of {name}, under the mount {mount}");
        }
    }
}

/// Which of the two verbs declares the lists `shared`.
#[derive(Clone, Copy, Debug)]
enum Scopes {
    BothInstance,
    BothShared,
    WiderShared,
    FirstShared,
}

/// Two verbs' declarations of one list add up, and a reference still shows only the lists it stores.
fn a_list_two_verbs_declare_is_shown_only_when_stored(store: &dyn Fn() -> Arc<dyn Store>) {
    use Scopes::{BothInstance, BothShared, FirstShared, WiderShared};
    let declare = |shared: bool, default: &str| -> Vec<PropertyDef> {
        let scope = if shared { PropScope::Shared } else { PropScope::Instance };
        LISTS
            .map(|n| PropertyDef { scope, inherit: !shared, ..prop(n, Subject::Public, Some(Value::from(default))) })
            .to_vec()
    };
    for scopes in [BothInstance, BothShared, WiderShared, FirstShared] {
        for held in [None, Some("held")] {
            for mount in [true, false] {
                let cell = format!("{scopes:?}, under the mount {mount}, above {held:?}");
                let mut r = rig_with(store(), declare(matches!(scopes, BothShared | FirstShared), "first"), mount);
                r.declare_wider(declare(matches!(scopes, BothShared | WiderShared), "wider"));
                let above: Vec<_> = held.iter().flat_map(|v| LISTS.map(|n| (n, *v))).collect();
                r.put(&r.at(1), &above);
                let leaf = r.at(2);
                r.put(&leaf, &[("note", "n")]);
                // Verb state at the first verb's home: read when every declaration is shared, never otherwise.
                let state = LISTS.map(|n| (n.to_string(), Value::from("state")));
                r.fs.put_attrs(&format!("@shared/{}", r.root), &BTreeMap::from(state)).expect("shared state");
                let rule = r.exec.ctx.registry.resolve_property(&leaf, "connectors").expect("declared");
                let all_shared = matches!(scopes, BothShared);
                assert_eq!(rule.shared_path(), all_shared.then_some(r.root.as_str()), "{cell}");

                // `default` is the most specific instance declaration's.
                let default = if matches!(scopes, FirstShared) { "wider" } else { "first" };
                let elsewhere = (!mount).then(|| Value::from(held.unwrap_or(default)));
                for name in LISTS {
                    let want = |surface: &str| match (all_shared, surface) {
                        (false, _) => elsewhere.clone(),
                        (true, s) if s == "get-at" || s.starts_with("bound") => (!mount).then(|| Value::from("state")),
                        (true, _) => None,
                    };
                    for (surface, got) in surfaces(&r, &leaf, name) {
                        assert_eq!(got, want(surface), "{surface} of {name}: {cell}");
                    }
                    let got = bound_frame(&r, &leaf, &r.wider).get_value(name.into()).expect("get");
                    assert_eq!(got, want("bound get"), "bound get, declared by the second verb, of {name}: {cell}");
                }
                // The walk takes `default` from the first verb, so it applies where that one is instance.
                if matches!(scopes, BothInstance | WiderShared) {
                    let walked = reference(&r, &leaf, &bob(), Held::NOTHING).expect("walk");
                    for name in LISTS {
                        assert_eq!(walked.get(name).map(|w| w.1.clone()), elsewhere, "the walk, {name}: {cell}");
                    }
                }
                let shape = r.exec.ctx.object_shape_checked(&leaf, &bob()).expect("shape");
                let shown = shape.properties.iter().filter(|p| LISTS.contains(&p.as_str())).count();
                let want = if mount || all_shared { 0 } else { 2 };
                assert_eq!(shown, want, "shape: {cell}: {:?}", shape.properties);
                let mask = BTreeSet::from(LISTS.map(String::from));
                let prefix = format!("{}/", r.root);
                for name in LISTS {
                    let filter = Some((name, held.unwrap_or(default)));
                    let page = r.exec.ctx.list_page(&prefix, filter, &mask, 10, None, &bob(), None).expect("listing");
                    let found = page.0.iter().any(|row| row.path == leaf);
                    assert_eq!(found, !mount && !all_shared, "filter on {name}: {cell}");
                }

                // What the reference stores is its own; a `shared` name's member is never part of the object.
                r.put(&leaf, &[("note", "n"), ("connectors", "own"), ("verifiers", "own")]);
                for name in LISTS {
                    for (surface, got) in surfaces(&r, &leaf, name) {
                        let through_verb = surface == "get-at" || surface.starts_with("bound");
                        let want = match all_shared {
                            false => Some(Value::from("own")),
                            true if through_verb => (!mount).then(|| Value::from("state")),
                            true => None,
                        };
                        assert_eq!(got, want, "{surface} of a stored {name}: {cell}");
                    }
                }
            }
        }
    }
}

fn reference_list_cells(store: &dyn Fn() -> Arc<dyn Store>) {
    a_list_two_verbs_declare_is_shown_only_when_stored(store);
    a_shared_list_is_not_read_through_a_reference(store);
    a_reference_shows_only_the_lists_it_stores(store);
    a_references_lists_are_not_looked_for_elsewhere(store);
}

#[test]
fn a_list_two_verbs_declare_is_shown_only_when_stored_mem() {
    a_list_two_verbs_declare_is_shown_only_when_stored(&mem);
}

#[test]
fn a_reference_shows_only_the_lists_it_stores_mem() {
    a_reference_shows_only_the_lists_it_stores(&mem);
}

#[test]
fn a_shared_list_is_not_read_through_a_reference_mem() {
    a_shared_list_is_not_read_through_a_reference(&mem);
}

#[test]
fn a_references_lists_are_not_looked_for_elsewhere_mem() {
    a_references_lists_are_not_looked_for_elsewhere(&mem);
}

#[test]
fn a_references_lists_over_the_filesystem_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"));
    reference_list_cells(&move || fs.clone());
}

// ---- what a read's walk costs with folder rules off ----

/// How often each folder above `leaf` (at `depth`) was read since `from`, the nearest first.
fn folder_reads(r: &Rig, from: usize, depth: usize) -> Vec<usize> {
    (1..depth).rev().map(|i| r.reads_of(from, &r.at(i))).collect()
}

/// The owner's read reads no folder. Another reader's reads one record per folder, up to the nearest `$policy`
/// and not past it, and a listing page reads each once.
#[test]
fn a_read_with_folder_rules_off_reads_no_more_folders_than_it_needs() {
    let mut r = rig_with(mem(), Vec::new(), false);
    Arc::get_mut(&mut r.exec).expect("sole owner").set_policy_inheritance(false);
    let hands_down = json!({ "read": ["public"], "inherit": ["read"] }).to_string();
    let alice = [("$owner", "alice"), ("note", "n")];
    for depth in [1, 4] {
        r.put(&r.at(depth), &[("$owner", "alice"), ("$policy", &hands_down)]);
    }
    let leaf = r.at(10);
    r.put(&leaf, &alice);
    // The deepest path, under a top folder of its own with no `$policy` above it.
    let other = format!("{}far", r.root);
    let above_far = |segments: usize| format!("{other}{}", "/s".repeat(segments - 1));
    let far = above_far(32);
    r.put(&far, &alice);

    for path in [&leaf, &far] {
        let from = r.fs.get_attrs_log().len();
        assert!(r.read(path, &who("alice")).expect("no fault").is_some());
        let others = r.fs.get_attrs_log()[from..].iter().filter(|p| *p != path).count();
        assert_eq!(others, 0, "the owner's read of {path}");
    }

    let from = r.fs.get_attrs_log().len();
    assert!(r.read(&leaf, &bob()).expect("no fault").is_some());
    assert_eq!(folder_reads(&r, from, 10), [1, 1, 1, 1, 1, 1, 0, 0, 0], "up to the folder at depth 4");

    let from = r.fs.get_attrs_log().len();
    assert!(r.read(&far, &bob()).expect("no fault").is_none());
    let reads: Vec<usize> = (1..32).map(|i| r.reads_of(from, &above_far(i))).collect();
    assert_eq!(reads, [1; 31], "one record for each folder above the deepest path");

    let prefix = format!("{}/", r.at(9));
    let listed: Vec<String> = (0..3).map(|i| format!("{prefix}x{i}")).collect();
    for path in &listed {
        r.put(path, &alice);
    }
    let from = r.fs.get_attrs_log().len();
    let page = r.exec.ctx.list_page(&prefix, None, &BTreeSet::new(), 10, None, &bob(), None).expect("listing");
    assert_eq!(page.0.len(), 4, "the leaf and the three beside it");
    assert_eq!(folder_reads(&r, from, 10), [1, 1, 1, 1, 1, 1, 0, 0, 0], "a page reads each folder once");
}

// ---- differential against the per-property walk ----

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize].clone()
    }
}

const DIFF_NAMES: [&str; 4] = ["p", "q", "r", "value"];

fn diff_props() -> Vec<PropertyDef> {
    vec![
        prop("p", Subject::Prop("reader".into()), None),
        prop("q", Subject::Public, Some(Value::from("dq"))),
        prop("r", Subject::Owner, Some(Value::from("dr"))),
        // The member name a secret mount withholds on its slots.
        prop("value", Subject::Public, None),
    ]
}

fn random_record(rng: &mut Rng, level: usize, leaf: bool) -> crate::store::Attrs {
    let mut attrs = BTreeMap::new();
    let owner = match rng.below(12) {
        0 => Some(Value::from(7)),
        1 | 2 => Some(Value::from("bob")),
        3 => Some(Value::from("anonymous")),
        4 => None,
        _ => Some(Value::from("alice")),
    };
    if let Some(owner) = owner {
        attrs.insert("$owner".to_string(), owner);
    }
    let hands_down = |read: &str| json!({ "read": [read], "inherit": ["read"] }).to_string();
    let policy = match rng.below(22) {
        0 => Some(Value::from("{not json")),
        1 => Some(Value::from(policy_json(true, "public"))),
        2 => Some(Value::from(policy_json(true, "owner"))),
        3 | 11..=16 => Some(Value::from(policy_json(false, "public"))),
        4 => Some(Value::from(policy_json(false, "owner"))),
        5 | 6 => Some(Value::from(hands_down("public"))),
        7 => Some(Value::from(hands_down("owner"))),
        8 => Some(Value::from(policy_json(false, "inherited"))),
        9 => Some(Value::from(policy_json(true, "inherited"))),
        10 => Some(Value::from(hands_down("inherited"))),
        _ => None,
    };
    if let Some(p) = policy {
        attrs.insert("$policy".to_string(), p);
    }
    attrs.insert("reader".to_string(), Value::from(rng.pick(&["bob", "bob", "nobody"])));
    for name in DIFF_NAMES {
        if rng.below(if leaf { 6 } else { 2 }) == 0 {
            attrs.insert(name.to_string(), Value::from(format!("{name}{level}")));
        }
    }
    attrs
}

/// Chains made mostly of holders, several of them admitted by their own `$policy` below an anchor, which
/// [`random_record`] almost never produces: the answer then turns on which of them is nearest.
fn layered_record(rng: &mut Rng, level: usize, leaf: bool) -> crate::store::Attrs {
    let mut attrs = BTreeMap::from([("$owner".to_string(), Value::from("alice"))]);
    let policy = match rng.below(14) {
        _ if leaf => Some(policy_json(false, "public")),
        0 => Some(policy_json(true, "owner")),
        1 => Some(policy_json(true, "public")),
        2..=6 => Some(policy_json(false, "public")),
        7 | 8 => Some(policy_json(false, "inherited")),
        _ => None,
    };
    if let Some(p) = policy {
        attrs.insert("$policy".to_string(), Value::from(p));
    }
    attrs.insert("reader".to_string(), Value::from("bob"));
    for name in DIFF_NAMES {
        if !leaf && rng.below(4) != 0 {
            attrs.insert(name.to_string(), Value::from(format!("{name}{level}")));
        }
    }
    attrs
}

type Inherited = BTreeMap<String, (Option<String>, Value)>;

/// The second verb's declarations: other read lists, and defaults and `inherit` that must not count.
fn wider_props() -> Vec<PropertyDef> {
    let over = |name: &str, read: Subject, default: &str| PropertyDef {
        inherit: false,
        ..prop(name, read, Some(Value::from(default)))
    };
    vec![
        over("p", Subject::Prop("second".into()), "wp"),
        over("q", Subject::Prop("reader".into()), "wq"),
        over("r", Subject::Public, "wr"),
        over("value", Subject::Prop("second".into()), "wv"),
    ]
}

/// The nearest-holder walk of each property on its own, the reference for the pass.
fn reference(r: &Rig, path: &str, principal: &Principal, held: Held<'_>) -> Result<Inherited, InvokeError> {
    let attrs = r.attrs(path);
    let mut out = Inherited::new();
    let table: Vec<&PropertyDef> = r.props.iter().chain(&r.wider).collect();
    let mount = r.exec.ctx.secrets_mount_pattern.as_deref();
    // A reference's own lists are never filled in. `inherit` and `default` are the first verb's.
    for p in r.props.iter().filter(|p| !attrs.contains_key(&p.name)) {
        if crate::secrets::is_mount_list_member(mount, path, &p.name) {
            continue;
        }
        match r.exec.ctx.inherited_holder_value_over(path, &table, &p.name, principal, held)? {
            Some((holder, v)) => drop(out.insert(p.name.clone(), (Some(holder), v))),
            None => {
                let owner = acl_owner_of(&attrs, None);
                let admitted = table
                    .iter()
                    .filter(|d| d.name == p.name)
                    .all(|d| d.acl.allows_read_ctx(principal, &owner, Some(&attrs)));
                if let Some(d) = p.default.as_ref().filter(|_| admitted) {
                    out.insert(p.name.clone(), (None, d.clone()));
                }
            }
        }
    }
    Ok(out)
}

#[derive(Default, Debug)]
struct Seen {
    inherited: usize,
    refused_object: usize,
    defaulted: usize,
    faulted: usize,
    hidden: usize,
    hidden_defaults: usize,
}

fn class(e: InvokeError) -> (u16, String) {
    let (status, code, ..) = served(e);
    (status, code)
}

/// A buffered creation has no `$owner` yet: its creator is its owner, so with folder rules off it supplies its
/// value to the creator whatever cannot be read above it.
#[test]
fn a_buffered_creation_supplies_its_creator_without_a_walk() {
    let mut r = rig(Arc::new(MemStore::new()), Subject::Public);
    Arc::get_mut(&mut r.exec).expect("unshared").set_policy_inheritance(false);
    let (above, holder, leaf) = (r.at(1), r.at(2), r.at(3));
    r.put(&above, &[("$policy", "not json")]);
    r.put_owned(&leaf, &[("note", "n")]);
    let attrs = BTreeMap::from([("p".to_string(), Value::from("held"))]);
    let wrote = attrs.keys().cloned().collect();
    let buf = ForeignBuf {
        attrs,
        stored: BTreeMap::new(),
        wrote,
        pending_create: true,
        ancestry_checked: None,
        deleted: false,
    };
    let buffered = ForeignBufs::from([(holder, buf)]);
    let held = Held { foreign: &buffered, deleted_bound: None };
    assert_eq!(r.get_at(&leaf, "p", held).expect("get-at"), Some(Value::from("held")));
}

/// One seeded chain: the pass (whole GET, bound snapshot, `get-at` over frame buffers) against the walk.
fn compare(store: Arc<dyn Store>, seed: u64, seen: &mut Seen, layered: bool, two: bool, folders: bool) {
    let rng = &mut Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut r = rig_with(store, diff_props(), true);
    if two {
        r.declare_wider(wider_props());
    }
    Arc::get_mut(&mut r.exec).expect("sole owner").set_policy_inheritance(folders);
    let depth = if layered { 6 } else { 2 + rng.below(5) as usize };
    let generate = if layered { layered_record } else { random_record };
    let random_record = |rng: &mut Rng, level: usize, leaf: bool| {
        let mut attrs = generate(rng, level, leaf);
        // Drawn only with the second verb, so the one-declaration chains are unchanged by it.
        if two {
            let second = if layered { "bob" } else { rng.pick(&["bob", "bob", "bob", "nobody"]) };
            attrs.insert("second".to_string(), Value::from(second));
        }
        attrs
    };
    // Nearest first.
    let mut above: Vec<(String, crate::store::Attrs)> = Vec::new();
    for i in 1..depth {
        if rng.below(8) != 0 {
            let attrs = random_record(rng, i, false);
            r.exec.ctx.store.put_attrs(&r.at(i), &attrs).expect("seed");
            above.insert(0, (r.at(i), attrs));
        }
    }
    let leaf = r.at(depth);
    r.exec.ctx.store.put_attrs(&leaf, &random_record(rng, depth, true)).expect("seed");
    let principal = who(rng.pick(&["bob", "bob", "alice"]));

    let buffer_at = r.at(1 + rng.below(depth as u64 - 1) as usize);
    // A creation: nothing is stored there, and its buffer has no `$owner` or `$policy` yet.
    let creating = rng.below(4) == 0;
    if creating {
        r.exec.ctx.store.put_attrs(&buffer_at, &BTreeMap::new()).expect("unseed");
        above.retain(|(path, _)| *path != buffer_at);
    }
    let stored = r.attrs(&buffer_at);
    let deleted = !creating && rng.below(3) == 0;
    let mut attrs = if deleted { BTreeMap::new() } else { random_record(rng, 90, false) };
    if creating {
        attrs.retain(|name, _| !name.starts_with('$'));
    }
    let buffered = if creating || rng.below(2) == 0 {
        let wrote = attrs.keys().cloned().collect();
        let buf = ForeignBuf { attrs, stored, wrote, pending_create: creating, ancestry_checked: None, deleted };
        ForeignBufs::from([(buffer_at, buf)])
    } else {
        ForeignBufs::new()
    };
    let bound = r.at(1 + rng.below(depth as u64 - 1) as usize);
    let empty = ForeignBufs::new();
    let held = Held { foreign: &buffered, deleted_bound: (rng.below(4) == 0).then_some(bound.as_str()) };

    if rng.below(3) == 0 {
        r.fs.fail_get_attrs(&r.at(1 + rng.below(depth as u64 - 1) as usize));
    }
    let ctx = &r.exec.ctx;
    let own = r.attrs(&leaf);
    let gate = ctx.reference_reads(&leaf, &own, &principal);

    // The whole GET: values, holders and error class.
    let want = match &gate {
        Ok(false) => Ok(None),
        Ok(true) => reference(&r, &leaf, &principal, Held { foreign: &empty, deleted_bound: None }).map(Some),
        Err(_) => Err(InvokeError::Unavailable(String::new())),
    };
    let got = ctx.read_object_from_attrs_held(&leaf, &own, &principal);
    match (want, got) {
        (Ok(None), Ok(None)) => seen.refused_object += 1,
        (Ok(Some(want)), Ok(Some((map, holders)))) => {
            for name in DIFF_NAMES.iter().filter(|n| !own.contains_key(**n)) {
                assert_eq!(map.get(*name), want.get(*name).map(|w| &w.1), "seed {seed}: GET value of {name}");
            }
            let want_holders: std::collections::BTreeSet<_> = want.values().filter_map(|w| w.0.clone()).collect();
            let got_holders: std::collections::BTreeSet<_> = holders.into_iter().collect();
            assert_eq!(got_holders, want_holders, "seed {seed}: GET holders");
            // A value is hidden when the nearest record that stores it is not the one that supplied it.
            let mut want_hidden = Vec::new();
            for p in r.props.iter().filter(|p| !own.contains_key(&p.name)) {
                let mount = Some(format!("{}/{{id}}", r.root));
                let nearest = above.iter().map(|(path, attrs)| (path, attrs)).find(|(path, attrs)| {
                    attrs.contains_key(&p.name)
                        && !crate::secrets::is_mount_value_member(mount.as_deref(), path, &p.name)
                });
                let place = match (nearest, want.get(&p.name)) {
                    (Some((path, _)), got) if got.and_then(|w| w.0.as_ref()) != Some(path) => {
                        Place::Ancestor(path.clone())
                    }
                    (None, None) if p.default.is_some() => Place::Default,
                    _ => continue,
                };
                want_hidden.push(Withheld { name: p.name.clone(), place });
            }
            let (_, withheld) = ctx.read_object_withheld(&leaf, &principal).expect("reads").expect("readable");
            let got_hidden: Vec<_> = withheld.into_iter().filter(|w| w.place != Place::Record).collect();
            assert_eq!(got_hidden, want_hidden, "seed {seed}: hidden values");
            seen.hidden += want_hidden.iter().filter(|w| w.place != Place::Default).count();
            seen.hidden_defaults += want_hidden.iter().filter(|w| w.place == Place::Default).count();
            seen.inherited += want.values().filter(|w| w.0.is_some()).count();
            seen.defaulted += want.values().filter(|w| w.0.is_none()).count();
        }
        (Err(want), Err(got)) => {
            assert_eq!(class(got), class(want), "seed {seed}: GET error");
            seen.faulted += 1;
        }
        (want, got) => panic!("seed {seed}: GET {got:?}, the walk says {want:?}"),
    }

    // The bound snapshot keeps, per property, the holder and value the walk picks.
    if matches!(gate, Ok(true)) {
        let want = reference(&r, &leaf, &principal, Held { foreign: &empty, deleted_bound: None });
        match (want, r.snapshot(&leaf, &principal)) {
            (Ok(want), Ok(data)) => {
                let want: BTreeMap<_, _> = want.into_iter().filter_map(|(n, (h, v))| Some((n, (h?, v)))).collect();
                assert_eq!(data.inherited, want, "seed {seed}: snapshot");
            }
            (Err(want), Err(got)) => assert_eq!(class(got), class(want), "seed {seed}: snapshot error"),
            (want, got) => panic!("seed {seed}: snapshot {:?}, the walk says {want:?}", got.map(|d| d.inherited)),
        }
    }

    // `get-at` through the frame's buffers and a deleted bound object.
    for name in DIFF_NAMES.iter().filter(|n| !own.contains_key(**n)) {
        if !matches!(gate, Ok(true)) {
            break;
        }
        // A mount slot's own secret member is never read through `get-at`.
        let slot = crate::secrets::is_mount_value_member(Some(&format!("{}/{{id}}", r.root)), &leaf, name);
        let want = reference(&r, &leaf, &bob(), held).map(|m| m.get(*name).filter(|_| !slot).map(|w| w.1.clone()));
        let bob_reads = ctx.reference_reads(&leaf, &own, &bob());
        let got = r.get_at(&leaf, name, held);
        match (bob_reads, want, got) {
            // Answered before anything is judged.
            (_, _, Ok(got)) if slot => assert_eq!(got, None, "seed {seed}: get-at {name} of a slot member"),
            (Ok(true), Ok(want), Ok(got)) => assert_eq!(got, want, "seed {seed}: get-at {name}"),
            (Ok(false), _, Ok(got)) => assert_eq!(got, None, "seed {seed}: get-at {name} of a refused object"),
            // The reference reads every property, so it can meet the fault where one property does not.
            (Ok(true), Err(_), Ok(_)) => {}
            (_, _, Err(got)) => assert_eq!(class(got).0, 503, "seed {seed}: get-at {name} error"),
            (gate, want, got) => panic!("seed {seed}: get-at {name} {got:?}, walk {want:?}, gate {gate:?}"),
        }
    }
}

fn differential(store: &dyn Fn() -> Arc<dyn Store>, seeds: std::ops::Range<u64>, two: bool) {
    let mut seen = Seen::default();
    let n = 2 * (seeds.end - seeds.start) as usize;
    for seed in seeds {
        for folders in [true, false] {
            compare(store(), seed, &mut seen, false, two, folders);
        }
    }
    // The generator must keep reaching every outcome, or the comparison is vacuous.
    assert!(seen.hidden > n / 4 && seen.hidden_defaults > n / 40, "{seen:?} over {n} chains");
    assert!(
        seen.inherited > n / 4 && seen.refused_object > n / 20 && seen.defaulted > n / 10 && seen.faulted > n / 40,
        "{seen:?} over {n} chains"
    );
}

#[test]
fn the_pass_answers_as_the_per_property_walk_does() {
    differential(&mem, 0..3000, false);
}

#[test]
fn the_pass_answers_as_the_walk_does_with_two_declarations_of_each_name() {
    differential(&mem, 0..3000, true);
}

fn layered_differential(store: &dyn Fn() -> Arc<dyn Store>, seeds: std::ops::Range<u64>, two: bool) {
    let mut seen = Seen::default();
    let n = 2 * (seeds.end - seeds.start) as usize;
    for seed in seeds {
        for folders in [true, false] {
            compare(store(), seed, &mut seen, true, two, folders);
        }
    }
    assert!(seen.inherited > n / 2 && seen.hidden > n / 4, "{seen:?} over {n} chains");
}

#[test]
fn the_pass_answers_as_the_per_property_walk_does_on_layered_chains() {
    layered_differential(&mem, 0..3000, false);
}

#[test]
fn the_pass_answers_as_the_walk_does_with_two_declarations_on_layered_chains() {
    layered_differential(&mem, 0..3000, true);
}

#[cfg(feature = "postgres")]
mod pg {
    use super::*;

    /// A store per call over `RESTACT_DATABASE_URL`, or `None` (skip) when it is unset.
    fn pg_stores() -> Option<impl Fn() -> Arc<dyn Store>> {
        let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP postgres leg of inherit_one_pass_tests: RESTACT_DATABASE_URL unset");
            return None;
        };
        let backend = crate::pg::test_support::backend(&url).expect("connect the PostgreSQL test backend");
        Some(move || {
            Arc::new(crate::pg::PgStore::from_backend_with_object_cap(backend.clone(), None)) as Arc<dyn Store>
        })
    }

    fn shared() -> std::sync::RwLockReadGuard<'static, ()> {
        crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn pg_sf_one_pass_holds_one_record_and_reads_once() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        let calls: [(&str, Call, bool); 6] = [
            ("GET", call_repr, true),
            ("If-Match", call_if_match, true),
            ("bound snapshot", call_snapshot, true),
            ("object read", call_read, true),
            ("?meta=access", call_access, false),
            ("get-at", call_get_at, true),
        ];
        for (what, call, loads) in calls {
            assert_one_live(what, &store, call, loads);
        }
        one_read_and_parse_per_ancestor(&store);
    }

    #[test]
    fn pg_sf_one_pass_bound() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        values_over_the_bound_are_refused(&store);
        used_defaults_count(&store);
    }

    #[test]
    fn pg_sf_one_pass_bound_verbs() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        bound_verb_cells(&store);
    }

    #[test]
    fn pg_sf_a_frame_on_lent_authority_reads_an_inherited_value_afresh() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        lent_frames::read_afresh(&store);
    }

    #[test]
    fn pg_sf_the_guards_of_a_frame_on_lent_authority() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        lent_frames::guards(&store);
    }

    #[test]
    fn pg_sf_a_references_own_lists() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        reference_list_cells(&store);
    }

    #[test]
    fn pg_sf_one_pass_guards() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        guards(&store);
    }

    #[test]
    fn pg_sf_the_pass_answers_as_the_walk_does() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        differential(&store, 0..300, false);
    }

    #[test]
    fn pg_sf_the_pass_answers_as_the_walk_does_with_two_declarations() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        differential(&store, 0..300, true);
    }

    #[test]
    fn pg_sf_the_pass_answers_as_the_walk_does_on_layered_chains() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        layered_differential(&store, 0..100, false);
    }

    #[test]
    fn pg_sf_the_pass_answers_as_the_walk_does_with_two_declarations_on_layered_chains() {
        let _shared = shared();
        let Some(store) = pg_stores() else { return };
        layered_differential(&store, 0..100, true);
    }
}
// ---- a frame on lent authority ----

mod lent_frames {
    use super::*;
    use crate::registrations::RegState;
    use crate::store::RegistrationRecord;
    use crate::wasm_exec::{NativeCtx, NativeVerbSpec};
    use std::sync::Mutex;

    /// How the reading frame comes to run.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Frame {
        /// A `runs_as=owner` verb another caller invokes.
        Owner,
        /// A verb composed by a `runs_as=owner` verb.
        Composed,
        Hook,
        /// A schedule's target, fired by the sweep.
        Schedule,
        /// A subscription's target, fired by a delivery.
        Subscription,
        /// A verb that runs as its caller.
        Caller,
    }

    /// What happens to the holder's `q` between the two gets.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Change {
        /// A composed child writes it.
        Child,
        /// Another request writes it.
        Request,
        /// Another request removes it.
        Removed,
    }

    fn lent_rig(store: Arc<dyn Store>, atomic: bool, read: Subject) -> Rig {
        let mut r = rig(store, read);
        Arc::get_mut(&mut r.exec).expect("not shared yet").set_atomic_invocation(atomic);
        r
    }

    fn native(
        r: &Rig,
        route: &str,
        runs_as_owner: bool,
        declared: bool,
        calls: &[&str],
        handler: impl Fn(&mut NativeCtx) -> Result<String, InvocationError> + Send + Sync + 'static,
    ) {
        let policy = Policy {
            owner: "alice".into(),
            read: vec![Subject::Public],
            execute: vec![Subject::Public],
            write: vec![Subject::Owner],
        };
        let mut spec = NativeVerbSpec::new(VerbKind::Action, policy);
        spec.limits.wall_clock_ms = WALL_MS;
        spec.granted_data = true;
        spec.granted_compose = !calls.is_empty();
        spec.allowed_calls = calls.iter().map(|c| c.to_string()).collect();
        spec.runs_as_owner = runs_as_owner;
        if declared {
            spec.data_properties = r.props.clone();
        }
        r.exec.register_native_verb(route, spec, Arc::new(move |c| handler(c).map(String::into_bytes)));
    }

    fn q(c: &mut NativeCtx) -> String {
        match c.get_value("q") {
            Ok(Some(v)) => v.as_str().unwrap_or("not text").to_string(),
            Ok(None) => "none".into(),
            Err(e) => e.code,
        }
    }

    /// Registers `target` as alice's (a subscription when `topic` is set, else a schedule) and fires it once
    /// through the host's own sweep or delivery.
    fn fire(r: &Rig, target: &str, topic: Option<&str>) {
        // The firing runs on the runtime's blocking threads, where the bound override is per thread.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .on_thread_start(|| std::mem::forget(LimitOverride::set(SMALL_BOUND)))
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let st = crate::tests::http_tests::mk_state(r.exec.clone(), None, Default::default());
            let regs = Arc::new(RegState::new(Arc::new(MemStore::new()), true, 1, 10, 1000, 0));
            let st = crate::tests::http_tests::with_regs(st, regs);
            let kind = if topic.is_some() { "subscription" } else { "schedule" };
            let mut record = json!({ "id": "lent-1", "kind": kind, "owner": "alice", "target": target,
                "created_at_unix": 0, "last_fired_unix": 0 });
            match topic {
                Some(t) => record["topic"] = json!(t),
                None => record["interval_seconds"] = json!(10),
            }
            let record: RegistrationRecord = serde_json::from_value(record).expect("record");
            st.regs.store.put_registration(&record).expect("persist");
            st.regs.test_insert(record);
            let fired = match topic {
                Some(t) => {
                    let ev = crate::events::Event {
                        seq: 1,
                        topic: t.into(),
                        name: "ping".into(),
                        data: "{}".into(),
                        ..Default::default()
                    };
                    crate::registrations::deliver_event(&st, &ev).await
                }
                None => crate::registrations::fire_due_schedules(&st, 1000).await,
            };
            assert_eq!(fired, 1, "the {kind} fired");
            st.regs.firings_idle().await;
        });
    }

    /// One frame of `kind` gets `q`, `q` changes on the holder, and it gets `q` again: what the two gets
    /// answered. It first gets `p`, a second inherited value of `beside` bytes.
    fn two_gets(
        store: Arc<dyn Store>,
        atomic: bool,
        kind: Frame,
        change: Change,
        beside: usize,
        declared: bool,
    ) -> String {
        let r = lent_rig(store, atomic, Subject::Public);
        let (holder, leaf) = (r.at(1), r.at(3));
        r.put_owned(&holder, &[("q", "old")]);
        r.put(&r.at(2), &[("p", &part(beside))]);
        r.put_owned(&leaf, &[("note", "n")]);
        let child = format!("{leaf}:change");
        let at = holder.clone();
        native(&r, &child, false, false, &[], move |c| {
            c.set_at(&at, "q", "new")?;
            Ok(String::new())
        });
        let reader = if kind == Frame::Hook { format!("{leaf}:onChange") } else { format!("{leaf}:read") };
        let out = Arc::new(Mutex::new(Vec::new()));
        let (seen, store, at, other) = (out.clone(), r.exec.ctx.store.clone(), holder.clone(), child.clone());
        native(&r, &reader, kind == Frame::Owner, declared, &[&child], move |c| {
            c.get_value("p")?.expect("the value beside");
            let first = q(c);
            match change {
                Change::Child => drop(c.compose(&other, Vec::new())?),
                Change::Request => store.put_attrs(&at, &record(&[("q", "new")])).expect("another write"),
                Change::Removed => store.put_attrs(&at, &record(&[])).expect("another write"),
            }
            seen.lock().expect("lock").push(format!("{first} {}", q(c)));
            Ok(String::new())
        });
        let invoke = |route: &str, who_: &str| r.exec.invoke(route, None, &who(who_), Vec::new()).map_err(served);
        match kind {
            Frame::Owner => drop(invoke(&reader, "bob").expect("invoke")),
            Frame::Caller => drop(invoke(&reader, "alice").expect("invoke")),
            Frame::Schedule => fire(&r, &reader, None),
            Frame::Subscription => fire(&r, &reader, Some("@host/lent")),
            Frame::Hook => {
                crate::wasm_exec::fire_hook(&r.exec.ctx, &leaf, "onChange", json!({}), None, None);
            }
            Frame::Composed => {
                let root = format!("{leaf}:root");
                let inner = reader.clone();
                native(&r, &root, true, false, &[&reader, &child], move |c| {
                    c.compose(&inner, Vec::new())?;
                    Ok(String::new())
                });
                invoke(&root, "bob").expect("invoke");
            }
        }
        let ran = out.lock().expect("lock").clone();
        assert_eq!(ran.len(), 1, "{kind:?} {change:?}: the reading verb ran once: {ran:?}");
        ran[0].clone()
    }

    /// Every arrangement of `kinds` and `changes` whose two gets did not answer `want`.
    fn two_gets_answer(
        store: &dyn Fn() -> Arc<dyn Store>,
        kinds: &[Frame],
        changes: &[Change],
        want: fn(Change) -> &'static str,
    ) {
        let _bound = LimitOverride::set(SMALL_BOUND);
        let mut wrong = Vec::new();
        let mut cells = 0;
        for atomic in [false, true] {
            for &kind in kinds {
                for &change in changes {
                    for beside in [10, SMALL_BOUND + 1] {
                        for declared in [true, false] {
                            cells += 1;
                            let got = two_gets(store(), atomic, kind, change, beside, declared);
                            if got != want(change) {
                                wrong.push(format!(
                                    "atomic={atomic} {kind:?} {change:?} beside={beside} declared={declared}: {got:?}"
                                ));
                            }
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{} of {cells} cells:\n{}", wrong.len(), wrong.join("\n"));
    }

    const CHANGES: [Change; 3] = [Change::Child, Change::Request, Change::Removed];

    fn current(change: Change) -> &'static str {
        if change == Change::Removed {
            "old none"
        } else {
            "old new"
        }
    }

    fn an_owner_switched_frame_reads_an_inherited_value_afresh(store: &dyn Fn() -> Arc<dyn Store>) {
        two_gets_answer(store, &[Frame::Owner], &CHANGES, current);
    }

    fn a_composed_frame_on_lent_authority_reads_an_inherited_value_afresh(store: &dyn Fn() -> Arc<dyn Store>) {
        two_gets_answer(store, &[Frame::Composed], &CHANGES, current);
    }

    fn a_hook_reads_an_inherited_value_afresh(store: &dyn Fn() -> Arc<dyn Store>) {
        two_gets_answer(store, &[Frame::Hook], &CHANGES, current);
    }

    fn a_schedule_firing_reads_an_inherited_value_afresh(store: &dyn Fn() -> Arc<dyn Store>) {
        two_gets_answer(store, &[Frame::Schedule], &CHANGES, current);
    }

    fn a_subscription_firing_reads_an_inherited_value_afresh(store: &dyn Fn() -> Arc<dyn Store>) {
        two_gets_answer(store, &[Frame::Subscription], &CHANGES, current);
    }

    fn a_frame_that_runs_as_its_caller_answers_repeated_gets_alike(store: &dyn Fn() -> Arc<dyn Store>) {
        two_gets_answer(store, &[Frame::Caller], &CHANGES, |_| "old old");
    }

    fn a_frame_on_lent_authority_reads_its_own_write_over_the_inherited_value(store: &dyn Fn() -> Arc<dyn Store>) {
        for atomic in [false, true] {
            let r = lent_rig(store(), atomic, Subject::Public);
            let (holder, leaf) = (r.at(1), r.at(3));
            r.put_owned(&holder, &[("q", "old")]);
            r.put_owned(&leaf, &[("note", "n")]);
            let route = format!("{leaf}:write");
            let (other, at) = (r.exec.ctx.store.clone(), holder.clone());
            native(&r, &route, true, true, &[], move |c| {
                let mut seen = vec![q(c)];
                c.set("q", "own")?;
                seen.push(q(c));
                other.put_attrs(&at, &record(&[("q", "new")])).expect("another write");
                seen.push(q(c));
                Ok(seen.join(" "))
            });
            assert_eq!(answer(&r, &route, "bob"), Ok("old own own".into()), "atomic={atomic}");
        }
    }

    /// The frame's own delete of the holder, which under `atomic-invocation` is still held at the second get.
    fn a_frame_on_lent_authority_reads_nothing_from_an_ancestor_it_deleted(store: &dyn Fn() -> Arc<dyn Store>) {
        for atomic in [false, true] {
            let r = lent_rig(store(), atomic, Subject::Public);
            let (holder, leaf) = (r.at(2), r.at(3));
            r.put(&r.at(1), &[("note", "n")]);
            r.put_owned(&holder, &[("q", "old")]);
            r.put_owned(&leaf, &[("note", "n")]);
            // Bound beside the holder: an object with verbs under it cannot be deleted by a verb.
            let bound = format!("{}/beside", r.at(1));
            let target = format!("{}/s", holder);
            r.put_owned(&target, &[("note", "n")]);
            r.put_owned(&bound, &[("note", "n")]);
            let route = format!("{target}:drop");
            let at = holder.clone();
            native(&r, &route, true, true, &[], move |c| {
                let first = q(c);
                let deleted = c.delete_at(&at).map_or_else(|e| e.code, |()| "deleted".into());
                Ok(format!("{first} {deleted} {}", q(c)))
            });
            assert_eq!(answer(&r, &route, "bob"), Ok("old deleted none".into()), "atomic={atomic}");
        }
    }

    fn a_single_get_on_lent_authority_returns_the_value(store: &dyn Fn() -> Arc<dyn Store>) {
        for atomic in [false, true] {
            for declared in [true, false] {
                let r = lent_rig(store(), atomic, Subject::Owner);
                let leaf = r.at(3);
                r.put_owned(&r.at(1), &[("q", "old")]);
                r.put_owned(&leaf, &[("note", "n")]);
                let route = format!("{leaf}:one");
                native(&r, &route, true, declared, &[], |c| Ok(q(c)));
                assert_eq!(answer(&r, &route, "bob"), Ok("old".into()), "atomic={atomic} declared={declared}");
            }
        }
    }

    fn a_single_get_on_lent_authority_fails_on_an_unreadable_holder(store: &dyn Fn() -> Arc<dyn Store>) {
        for atomic in [false, true] {
            for declared in [true, false] {
                let r = lent_rig(store(), atomic, Subject::Public);
                let (holder, leaf) = (r.at(1), r.at(3));
                r.put(&holder, &[("q", "old")]);
                // The leaf's own policy keeps its gate off the ancestors, so only the get reads the holder.
                r.put(&leaf, &[("$policy", &policy_json(false, "public"))]);
                let route = format!("{leaf}:one");
                native(&r, &route, true, declared, &[], |c| {
                    Ok(c.get_value("q")?.map_or_else(|| "none".into(), |v| v.to_string()))
                });
                let faults = r.fs.injected();
                r.fs.fail_get_attrs(&holder);
                let got = answer(&r, &route, "bob").map_err(|(status, code, ..)| (status, code));
                assert!(r.fs.injected() > faults, "the fault never fired");
                assert_eq!(got, Err((503, "unavailable".into())), "atomic={atomic} declared={declared}");
            }
        }
    }

    fn a_frame_on_lent_authority_preloads_no_inherited_value(store: &dyn Fn() -> Arc<dyn Store>) {
        for atomic in [false, true] {
            let r = lent_rig(store(), atomic, Subject::Public);
            let leaf = r.at(4);
            r.put(&r.at(1), &[("p", "held"), ("q", "held"), ("r", "held")]);
            r.put_owned(&leaf, &[("note", "n")]);
            let [declaring, plain] = [true, false].map(|declared| {
                let route = format!("{leaf}:idle{declared}");
                native(&r, &route, true, declared, &[], |_| Ok("ran".into()));
                let from = r.fs.get_attrs_log().len();
                assert_eq!(answer(&r, &route, "bob"), Ok("ran".into()));
                r.fs.get_attrs_log().len() - from
            });
            assert!(plain > 0, "no read was counted");
            assert_eq!(declaring, plain, "atomic={atomic}: records read by a verb declaring inherited values");
        }
    }

    pub(super) fn read_afresh(store: &dyn Fn() -> Arc<dyn Store>) {
        an_owner_switched_frame_reads_an_inherited_value_afresh(store);
        a_composed_frame_on_lent_authority_reads_an_inherited_value_afresh(store);
        a_hook_reads_an_inherited_value_afresh(store);
        a_schedule_firing_reads_an_inherited_value_afresh(store);
        a_subscription_firing_reads_an_inherited_value_afresh(store);
        a_frame_on_lent_authority_preloads_no_inherited_value(store);
    }

    pub(super) fn guards(store: &dyn Fn() -> Arc<dyn Store>) {
        a_frame_that_runs_as_its_caller_answers_repeated_gets_alike(store);
        a_frame_on_lent_authority_reads_its_own_write_over_the_inherited_value(store);
        a_frame_on_lent_authority_reads_nothing_from_an_ancestor_it_deleted(store);
        a_single_get_on_lent_authority_returns_the_value(store);
        a_single_get_on_lent_authority_fails_on_an_unreadable_holder(store);
    }

    macro_rules! on_mem {
        ($($cell:ident),* $(,)?) => {
            mod on_mem {
                $(#[test]
                fn $cell() {
                    super::$cell(&super::mem);
                })*
            }
        };
    }

    on_mem!(
        an_owner_switched_frame_reads_an_inherited_value_afresh,
        a_composed_frame_on_lent_authority_reads_an_inherited_value_afresh,
        a_hook_reads_an_inherited_value_afresh,
        a_schedule_firing_reads_an_inherited_value_afresh,
        a_subscription_firing_reads_an_inherited_value_afresh,
        a_frame_that_runs_as_its_caller_answers_repeated_gets_alike,
        a_frame_on_lent_authority_reads_its_own_write_over_the_inherited_value,
        a_frame_on_lent_authority_reads_nothing_from_an_ancestor_it_deleted,
        a_single_get_on_lent_authority_returns_the_value,
        a_single_get_on_lent_authority_fails_on_an_unreadable_holder,
        a_frame_on_lent_authority_preloads_no_inherited_value,
    );

    fn fs_stores() -> (tempfile::TempDir, impl Fn() -> Arc<dyn Store>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let fs: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"));
        (dir, move || fs.clone())
    }

    #[test]
    fn a_frame_on_lent_authority_reads_an_inherited_value_afresh_over_the_filesystem_store() {
        let (_dir, store) = fs_stores();
        read_afresh(&store);
    }

    #[test]
    fn the_guards_of_a_frame_on_lent_authority_over_the_filesystem_store() {
        let (_dir, store) = fs_stores();
        guards(&store);
    }
}
