//! The store reads and `$policy` parses of one guest `get` / `get-at` of an `inherit` member grow linearly
//! with path depth, and whatever is shared inside a call never outlives it, never lets an earlier record judge a newer
//! one, never stands in for a frame's buffer and never hides a store fault.
//!
//! The reads are counted at the store (`FaultStore`), the parses at `store::policy_parses`. The `pg_sf_` tests run the same cells over PostgreSQL.

use super::*;
use crate::policy::{PropAcl, Subject};
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use std::collections::HashSet;

fn bob() -> Principal {
    Principal { subject: Some("bob".into()), ..Default::default() }
}

/// A host with policy inheritance on whose verb `decl` (not the caller's) declares `p` `inherit` under `root/`,
/// readable as `read` says.
struct Rig {
    exec: WasmtimeExecutor,
    fs: Arc<FaultStore>,
    root: String,
}

fn rig(store: Arc<dyn Store>, read: Subject) -> Rig {
    let fs = FaultStore::new(store);
    let dynamic: Arc<dyn Store> = fs.clone();
    let mut exec = WasmtimeExecutor::new(dynamic).expect("executor");
    exec.set_policy_inheritance(true);
    // Unique per rig: the PostgreSQL cells share one database.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos();
    let root = format!("igr{nanos:x}x{}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let decl = PropertyDef {
        name: "p".to_string(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: true,
        acl: PropAcl { read: vec![read], write: vec![Subject::Owner] },
    };
    let policy = Policy::default_for("alice");
    exec.ctx.registry.insert(&format!("{root}/"), "decl", declaring_verb(decl, policy));
    Rig { exec, fs, root }
}

pub(super) fn declaring_verb(prop: PropertyDef, policy: Policy) -> DeployedVerb {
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
        policy,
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
        data_properties: vec![prop.into()],
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: None,
    }
}

/// A `$policy` record; `marked` makes it an anchor for descendants.
fn policy_json(marked: bool, read: &str) -> String {
    let mut rec = serde_json::json!({ "read": [read], "write": ["owner"], "delete": ["owner"] });
    if marked {
        rec["inherit"] = serde_json::Value::Bool(true);
    }
    rec.to_string()
}

/// A record with no `$policy` is `anonymous`'s, so anyone reads it: these cells are about the walk for values.
fn record(extra: &[(&str, &str)]) -> crate::store::Attrs {
    let mut attrs = BTreeMap::new();
    let owner = if extra.iter().any(|(k, _)| *k == "$policy") { "alice" } else { "anonymous" };
    attrs.insert("$owner".to_string(), serde_json::Value::from(owner));
    for (k, v) in extra {
        attrs.insert((*k).to_string(), serde_json::Value::from(*v));
    }
    attrs
}

impl Rig {
    /// The path of `segments` segments under this rig's root (1 is the root itself).
    fn at(&self, segments: usize) -> String {
        format!("{}{}", self.root, "/s".repeat(segments - 1))
    }

    fn put(&self, path: &str, extra: &[(&str, &str)]) {
        self.exec.ctx.store.put_attrs(path, &record(extra)).expect("seed");
    }

    fn get_at(&self, path: &str, buffered: &ForeignBufs) -> Result<Option<serde_json::Value>, InvokeError> {
        self.exec.ctx.object_get_at_checked(path, "p", &bob(), Held { foreign: buffered, deleted_bound: None })
    }

    /// The bound `get` of `p`, which the invoking verb does not declare.
    fn bound_get(&self, path: &str, buffered: &ForeignBufs) -> Result<Option<serde_json::Value>, InvokeError> {
        let attrs = self.exec.ctx.store.get_attrs(path).expect("the bound record");
        let found = self.exec.ctx.inherit_candidate(
            path,
            &attrs,
            &bob(),
            "p",
            Held { foreign: buffered, deleted_bound: None },
        )?;
        Ok(found.expect("p is an inheritable declaration").map(|(_, v)| v))
    }

    fn reads<T>(&self, f: impl FnOnce(&Self) -> T) -> (usize, T) {
        let before = self.fs.get_attrs_log().len();
        let out = f(self);
        (self.fs.get_attrs_log().len() - before, out)
    }
}

/// A chain of `depth` segments, no `$policy` anywhere, every ancestor storing `p` that the caller may not read.
fn refusing_chain(store: Arc<dyn Store>, depth: usize) -> (Rig, String) {
    let r = rig(store, Subject::Owner);
    for i in 1..depth {
        r.put(&r.at(i), &[("p", "held")]);
    }
    let leaf = r.at(depth);
    r.put(&leaf, &[("note", "n")]);
    (r, leaf)
}

/// Reads of one call at two depths: at most 3 per segment, and doubling the depth at most about doubles them.
fn assert_linear(what: &str, store: &dyn Fn() -> Arc<dyn Store>, depths: [usize; 2], call: &dyn Fn(&Rig, &str)) {
    assert_linear_within(3, what, store, depths, call);
}

fn assert_linear_within(
    per_segment: usize,
    what: &str,
    store: &dyn Fn() -> Arc<dyn Store>,
    depths: [usize; 2],
    call: &dyn Fn(&Rig, &str),
) {
    let counts = depths.map(|d| {
        let (r, leaf) = refusing_chain(store(), d);
        r.reads(|r| call(r, &leaf)).0
    });
    let [d1, d2] = depths;
    let [n1, n2] = counts;
    eprintln!("  {what}: depth {d1} -> {n1} reads, depth {d2} -> {n2} reads");
    let growth = d2 / d1;
    assert!(
        n1 <= per_segment * d1 && n2 <= per_segment * d2 && n2 <= growth * n1 + 4,
        "{what}: {n1} reads at depth {d1} and {n2} at depth {d2}; want at most {per_segment} per segment"
    );
}

fn get_at_case(r: &Rig, leaf: &str) {
    assert_eq!(r.get_at(leaf, &ForeignBufs::new()).expect("no fault"), None, "every holder refuses bob");
}

fn bound_get_case(r: &Rig, leaf: &str) {
    assert_eq!(r.bound_get(leaf, &ForeignBufs::new()).expect("no fault"), None, "every holder refuses bob");
}

/// The `set-at-if` compare: `get-at`'s answer for this caller, plus whether the caller may read `p` at all.
fn write_check_case(r: &Rig, leaf: &str) {
    let current = r.exec.ctx.store.get_attrs(leaf).expect("record");
    let expected = Some(serde_json::Value::from("guess"));
    let pre = WritePrecondition::Cas { compare: "p".to_string(), expected, called: "set-at-if" };
    let got = r.exec.ctx.check_write_precondition(leaf, &bob(), &current, &pre);
    assert!(matches!(got, Err(InvokeError::PreconditionFailed(_))), "the compare fails, got {got:?}");
}

fn mem() -> Arc<dyn Store> {
    Arc::new(MemStore::new())
}

#[test]
fn get_at_of_a_refused_inherited_member_reads_linearly() {
    assert_linear("get-at", &mem, [16, 32], &get_at_case);
}

#[test]
fn bound_get_of_a_refused_inherited_member_reads_linearly() {
    assert_linear("bound get", &mem, [16, 32], &bound_get_case);
}

#[test]
fn get_at_and_bound_get_stay_linear_on_a_deep_path() {
    assert_linear("get-at (deep)", &mem, [100, 200], &get_at_case);
    assert_linear("bound get (deep)", &mem, [100, 200], &bound_get_case);
}

#[test]
fn set_at_if_compare_of_a_refused_inherited_member_reads_linearly() {
    assert_linear("set-at-if compare", &mem, [16, 32], &write_check_case);
}

/// Only the farthest holder admits the caller, so both the compare and its may-read check walk the whole path.
#[test]
fn set_at_if_compare_of_a_member_the_farthest_holder_admits_reads_linearly() {
    let [(n1, d1), (n2, d2)] = [16, 32].map(|d| {
        let (r, leaf) = refusing_chain(mem(), d);
        r.put(&r.at(1), &[("$owner", "bob"), ("p", "held")]);
        assert_eq!(r.get_at(&leaf, &ForeignBufs::new()).expect("no fault"), Some(s("held")), "the root admits bob");
        (r.reads(|r| write_check_case(r, &leaf)).0, d)
    });
    // Two lookups, so up to 5 reads per segment.
    assert!(n1 <= 5 * d1 && n2 <= 5 * d2 && n2 <= 2 * n1 + 4, "{n1} reads at depth {d1} and {n2} at depth {d2}");
}

/// `shape`/`shape-at` of one object, and a one-row `query`, share ancestor reads.
#[test]
fn shape_and_query_of_a_refused_inherited_member_read_linearly() {
    assert_linear("shape", &mem, [16, 32], &|r, leaf| {
        let shape = r.exec.ctx.object_shape_checked_until(leaf, &bob(), None).expect("shape");
        assert_eq!(shape.properties, vec!["note".to_string()]);
    });
    assert_linear("query", &mem, [16, 32], &|r, leaf| {
        let (prefix, _) = leaf.rsplit_once('/').expect("a parent");
        let (rows, _) = r
            .exec
            .ctx
            .query_objects_capped(TokenPlane::Query, &format!("{prefix}/"), None, false, None, 10, None, &bob(), 100)
            .expect("query");
        assert_eq!(rows.len(), 1);
    });
}

// ---- guards: true of any sharing of reads ----

/// Ancestors `at(1)` (the marked, public anchor) to `at(3)`; the leaf has its own `$policy`, so only the
/// inherited lookup walks the ancestors.
fn anchored_chain(store: Arc<dyn Store>, read: Subject) -> (Rig, String) {
    let r = rig(store, read);
    r.put(&r.at(1), &[("$policy", &policy_json(true, "public"))]);
    r.put(&r.at(2), &[("note", "n")]);
    r.put(&r.at(3), &[("note", "n")]);
    let leaf = r.at(4);
    r.put(&leaf, &[("$policy", &policy_json(false, "public"))]);
    (r, leaf)
}

type Lookup = fn(&Rig, &str, &ForeignBufs) -> Result<Option<serde_json::Value>, InvokeError>;

const LOOKUPS: [(&str, Lookup); 2] = [("get-at", Rig::get_at), ("bound get", Rig::bound_get)];

fn s(v: &str) -> serde_json::Value {
    serde_json::Value::from(v)
}

/// What one call read is not what the next one decides on: after a grant, a refusal and a store fault.
fn a_later_call_sees_what_was_written_since(store: &dyn Fn() -> Arc<dyn Store>) {
    for (what, lookup) in LOOKUPS {
        let (r, leaf) = anchored_chain(store(), Subject::Public);
        let none = ForeignBufs::new();
        r.put(&r.at(3), &[("p", "v1")]);
        assert_eq!(lookup(&r, &leaf, &none).expect("call"), Some(s("v1")), "{what}");
        r.put(&r.at(3), &[("p", "v2")]);
        assert_eq!(lookup(&r, &leaf, &none).expect("call"), Some(s("v2")), "{what}: a holder's new value");
        r.put(&r.at(1), &[("$policy", &policy_json(true, "owner"))]);
        assert_eq!(lookup(&r, &leaf, &none).expect("call"), None, "{what}: the narrowed anchor");
        r.put(&r.at(1), &[("$policy", &policy_json(true, "public"))]);
        assert_eq!(lookup(&r, &leaf, &none).expect("call"), Some(s("v2")), "{what}: after a refused call");
        r.fs.fail_get_attrs(&r.at(1));
        assert!(matches!(lookup(&r, &leaf, &none), Err(InvokeError::Unavailable(_))), "{what}: faulted anchor");
        assert!(r.fs.injected() > 0, "{what}: the fault never fired");
        r.fs.heal();
        r.put(&r.at(3), &[("p", "v3")]);
        assert_eq!(lookup(&r, &leaf, &none).expect("call"), Some(s("v3")), "{what}: after a faulted call");
    }
}

/// The nearest holder's gate reads the anchor; then the anchor is narrowed and a farther holder gets a
/// value. The narrowed anchor governs that value, so the call never returns it.
fn an_anchor_read_earlier_does_not_judge_a_value_written_later(store: &dyn Fn() -> Arc<dyn Store>) {
    for (what, lookup) in LOOKUPS {
        let (r, leaf) = anchored_chain(store(), Subject::Prop("reader".into()));
        r.put(&r.at(3), &[("p", "near"), ("reader", "nobody")]);
        let (anchor, far, inner) = (r.at(1), r.at(2), r.exec.ctx.store.clone());
        let (narrowed, far_new) =
            (record(&[("$policy", &policy_json(true, "owner"))]), record(&[("p", "secret"), ("reader", "bob")]));
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = fired.clone();
        r.fs.after_next_get_attrs(
            &anchor.clone(),
            Box::new(move || {
                inner.put_attrs(&anchor, &narrowed).expect("narrow");
                inner.put_attrs(&far, &far_new).expect("write");
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let got = lookup(&r, &leaf, &ForeignBufs::new()).expect("call");
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst), "{what}: the anchor was never read");
        assert_eq!(got, None, "{what}: a value written after the narrowing was judged by the older anchor");
    }
}

/// The anchor is narrowed just after the holder is read: the call judges that holder by the newer anchor.
fn a_holder_is_judged_by_an_anchor_read_after_it(store: &dyn Fn() -> Arc<dyn Store>) {
    for (what, lookup) in LOOKUPS {
        let (r, leaf) = anchored_chain(store(), Subject::Public);
        r.put(&r.at(3), &[("p", "v")]);
        let (anchor, inner) = (r.at(1), r.exec.ctx.store.clone());
        let narrowed = record(&[("$policy", &policy_json(true, "owner"))]);
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = fired.clone();
        r.fs.after_next_get_attrs(
            &r.at(3),
            Box::new(move || {
                inner.put_attrs(&anchor, &narrowed).expect("narrow");
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let got = lookup(&r, &leaf, &ForeignBufs::new()).expect("call");
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst), "{what}: the holder was never read");
        assert_eq!(got, None, "{what}");
    }
}

/// `at(3)` holds `p` the caller may not read, so its gate reads the stored `at(2)`; `at(2)` itself is then
/// judged on the frame's buffer of it.
fn a_buffered_ancestor_is_judged_on_its_buffer(store: &dyn Fn() -> Arc<dyn Store>) {
    type Fields = &'static [(&'static str, &'static str)];
    let cases: [(&str, Fields, Fields, Option<&str>); 4] = [
        (
            "buffer admits, store refuses",
            &[("p", "old"), ("reader", "alice")],
            &[("p", "new"), ("reader", "bob")],
            Some("new"),
        ),
        (
            "buffer refuses, store admits",
            &[("p", "old"), ("reader", "bob")],
            &[("p", "new"), ("reader", "alice")],
            None,
        ),
        ("only the buffer holds it", &[("reader", "bob")], &[("p", "new"), ("reader", "bob")], Some("new")),
        ("the buffer removed it", &[("p", "old"), ("reader", "bob")], &[("reader", "bob")], None),
    ];
    for (case, stored, buffer, want) in cases {
        for (what, lookup) in LOOKUPS {
            let (r, leaf) = anchored_chain(store(), Subject::Prop("reader".into()));
            r.put(&r.at(3), &[("p", "near"), ("reader", "nobody")]);
            r.put(&r.at(2), stored);
            let buffered = ForeignBufs::from([(
                r.at(2),
                ForeignBuf {
                    attrs: record(buffer),
                    stored: record(stored),
                    wrote: buffer.iter().map(|(k, _)| k.to_string()).collect(),
                    pending_create: false,
                    ancestry_checked: None,
                    deleted: false,
                    noted: u64::MAX,
                    trail: Default::default(),
                    compared: Default::default(),
                },
            )]);
            let before = r.fs.get_attrs_log().len();
            let got = lookup(&r, &leaf, &buffered).expect("call");
            assert!(
                r.fs.get_attrs_log()[before..].contains(&r.at(2)),
                "{what}, {case}: the nearer holder's gate should have read the stored record"
            );
            assert_eq!(got, want.map(s), "{what}, {case}");
        }
    }
}

/// A fault on any ancestor is `Unavailable`, never a farther holder's value.
fn a_fault_on_any_ancestor_fails_closed(store: &dyn Fn() -> Arc<dyn Store>) {
    for (what, lookup) in LOOKUPS {
        let (r, leaf) = anchored_chain(store(), Subject::Prop("reader".into()));
        r.put(&r.at(1), &[("$policy", &policy_json(true, "public")), ("p", "far"), ("reader", "bob")]);
        r.put(&r.at(3), &[("p", "near"), ("reader", "nobody")]);
        let none = ForeignBufs::new();
        assert_eq!(lookup(&r, &leaf, &none).expect("call"), Some(s("far")), "{what}: control");
        for i in 1..=3 {
            let before = r.fs.injected();
            r.fs.fail_get_attrs(&r.at(i));
            let got = lookup(&r, &leaf, &none);
            assert!(matches!(got, Err(InvokeError::Unavailable(_))), "{what}: fault on ancestor {i}, got {got:?}");
            assert!(r.fs.injected() > before, "{what}: the fault on ancestor {i} never fired");
            r.fs.heal();
        }
    }
}

/// An ancestor the frame deleted, the bound object or one with an emptied buffer, holds nothing, and a farther
/// holder still answers. The nearest holder's gate reads the stored records of both, which never stand in for
/// what the frame holds.
fn a_deleted_ancestor_holds_nothing_for_the_frame(store: &dyn Fn() -> Arc<dyn Store>) {
    let r = rig(store(), Subject::Prop("reader".into()));
    let marked = policy_json(true, "public");
    r.put(&r.at(1), &[("$policy", &marked), ("p", "far"), ("reader", "bob")]);
    r.put(&r.at(2), &[("p", "buffered away"), ("reader", "bob")]);
    r.put(&r.at(3), &[("p", "deleted"), ("reader", "bob")]);
    r.put(&r.at(4), &[("p", "near"), ("reader", "nobody")]);
    let leaf = r.at(5);
    r.put(&leaf, &[("$policy", &policy_json(false, "public"))]);
    let deleted_buffer = ForeignBuf {
        attrs: BTreeMap::new(),
        stored: r.exec.ctx.store.get_attrs(&r.at(2)).expect("stored"),
        wrote: Default::default(),
        pending_create: false,
        ancestry_checked: None,
        deleted: true,
        noted: u64::MAX,
        trail: Default::default(),
        compared: Default::default(),
    };
    let buffered = ForeignBufs::from([(r.at(2), deleted_buffer)]);
    let bound = r.at(3);
    let held = Held { foreign: &buffered, deleted_bound: Some(&bound) };
    let attrs = r.exec.ctx.store.get_attrs(&leaf).expect("the bound record");
    let get_at = || r.exec.ctx.object_get_at_checked(&leaf, "p", &bob(), held).expect("get-at");
    let bound_get = || {
        let found = r.exec.ctx.inherit_candidate(&leaf, &attrs, &bob(), "p", held).expect("bound get");
        found.expect("p is an inheritable declaration").map(|(_, v)| v)
    };
    let before = r.fs.get_attrs_log().len();
    assert_eq!(get_at(), Some(s("far")));
    assert_eq!(bound_get(), Some(s("far")));
    let read = r.fs.get_attrs_log()[before..].to_vec();
    assert!(read.contains(&r.at(2)) && read.contains(&r.at(3)), "the stored records were never read: {read:?}");
    // An outer scope keeps the stored records of both, and they still do not stand in.
    let _memo = AncestorMemoScope::open();
    assert_eq!(get_at(), Some(s("far")), "under an outer scope");
    for (at, stored) in [(r.at(2), "buffered away"), (r.at(3), "deleted")] {
        let kept = memoised_record(&at).and_then(|a| a.get("p").cloned());
        assert_eq!(kept, Some(s(stored)), "{at}: the outer scope holds what is stored");
    }
    assert_eq!(get_at(), Some(s("far")), "over the memoised records");
    assert_eq!(bound_get(), Some(s("far")), "over the memoised records");
}

// ---- `$policy` parses ----

/// A chain of `depth` segments whose ancestors in the upper half store an unmarked `$policy`, the root a marked
/// one instead when `anchored`. Those in the lower half store `p`, which bob may not read, and no `$policy`,
/// so judging each of them walks every policy above.
fn policied_chain(store: Arc<dyn Store>, depth: usize, anchored: bool) -> (Rig, String) {
    let r = rig(store, Subject::Owner);
    for i in 1..depth {
        if i <= depth / 2 {
            r.put(&r.at(i), &[("$policy", &policy_json(anchored && i == 1, "public"))]);
        } else {
            r.put(&r.at(i), &[("p", "held")]);
        }
    }
    let leaf = r.at(depth);
    r.put(&leaf, &[("note", "n")]);
    (r, leaf)
}

type Chain = fn(Arc<dyn Store>, usize) -> (Rig, String);

fn unmarked_chain(store: Arc<dyn Store>, depth: usize) -> (Rig, String) {
    policied_chain(store, depth, false)
}

fn marked_chain(store: Arc<dyn Store>, depth: usize) -> (Rig, String) {
    policied_chain(store, depth, true)
}

/// Every ancestor stores an unmarked `$policy`, so each holder judges itself by its own.
fn self_governed_chain(store: Arc<dyn Store>, depth: usize) -> (Rig, String) {
    let r = rig(store, Subject::Owner);
    let policy = policy_json(false, "public");
    for i in 1..depth {
        let mut fields = vec![("$policy", policy.as_str())];
        if i > depth / 2 {
            fields.push(("p", "held"));
        }
        r.put(&r.at(i), &fields);
    }
    let leaf = r.at(depth);
    r.put(&leaf, &[("note", "n")]);
    (r, leaf)
}

type Call = fn(&Rig, &str);

const CALLS: [(&str, Call); 3] =
    [("get-at", get_at_case), ("bound get", bound_get_case), ("set-at-if compare", write_check_case)];

/// Parses of each call at two depths: at most 3 per segment, and doubling the depth at most about doubles them.
fn assert_parses_linear(shape: &str, chain: Chain, depths: [usize; 2]) {
    let mut over = Vec::new();
    for (what, call) in CALLS {
        let counts = depths.map(|d| {
            let (r, leaf) = chain(mem(), d);
            let before = crate::store::policy_parses::count();
            call(&r, &leaf);
            crate::store::policy_parses::count() - before
        });
        let [d1, d2] = depths;
        let [n1, n2] = counts;
        eprintln!("  {shape}, {what}: depth {d1} -> {n1} parses, depth {d2} -> {n2} parses");
        assert!(n1 > 0 && n2 > 0, "{shape}, {what}: the parse counter never fired");
        if !(n1 <= 3 * d1 && n2 <= 3 * d2 && n2 <= (d2 / d1) * n1 + 4) {
            over.push(format!("{what}: {n1} parses at depth {d1} and {n2} at depth {d2}"));
        }
    }
    assert!(over.is_empty(), "{shape}: want at most 3 parses per segment; {}", over.join("; "));
}

/// Whether an object's own policy leaves reading to what is above it, and the parses that takes.
#[test]
fn an_own_policy_is_parsed_only_if_it_can_name_what_is_above() {
    let rows = [
        (r#"{"read":["inherited"],"write":["owner"]}"#, true, 1),
        (r#"{"read":[" inherited ","owner"],"write":["owner"]}"#, true, 1),
        (r#"{"read":["\u0069nherited"],"write":["owner"]}"#, true, 1),
        (r#"{"read":["owner"],"write":["sub:inherited"]}"#, false, 1),
        (r#"{"read":["inherited""#, false, 1),
        (r#"{"read":["public"],"write":["owner"]}"#, false, 0),
        ("no policy", false, 0),
    ];
    for (raw, from_above, parses) in rows {
        let before = crate::store::policy_parses::count();
        assert_eq!(
            super::super::governor_hold::takes_from_above(Some(&serde_json::Value::from(raw))),
            from_above,
            "{raw}"
        );
        assert_eq!(crate::store::policy_parses::count() - before, parses, "{raw}: parses");
    }
}

#[test]
fn unmarked_policies_above_the_holders_are_parsed_linearly() {
    assert_parses_linear("unmarked", unmarked_chain, [16, 32]);
}

#[test]
fn unmarked_policies_above_the_holders_are_parsed_linearly_on_a_deep_path() {
    assert_parses_linear("unmarked (deep)", unmarked_chain, [100, 200]);
}

#[test]
fn policies_under_a_marked_anchor_are_parsed_linearly() {
    assert_parses_linear("anchored", marked_chain, [16, 32]);
}

#[test]
fn policies_under_a_marked_anchor_are_parsed_linearly_on_a_deep_path() {
    assert_parses_linear("anchored (deep)", marked_chain, [100, 200]);
}

#[test]
fn holders_with_their_own_policy_are_parsed_linearly() {
    assert_parses_linear("self-governed", self_governed_chain, [16, 32]);
    assert_parses_linear("self-governed (deep)", self_governed_chain, [100, 200]);
}

// ---- guards: a shared policy parse ----

/// A malformed record above two holders denies each of them (no value, never an error), however often it was
/// met, and a later call sees the repair.
fn a_malformed_ancestor_fails_closed_for_every_holder(store: &dyn Fn() -> Arc<dyn Store>) {
    let marked = policy_json(true, "public");
    let cases: [(&str, serde_json::Value, serde_json::Value, &str); 3] = [
        ("unparseable $policy", s("{not json"), s("alice"), "an ancestor's stored $policy is malformed"),
        ("non-string $policy", serde_json::Value::from(7), s("alice"), "an ancestor's stored $policy is malformed"),
        ("non-string $owner", s(&marked), serde_json::Value::from(7), "an ancestor's stored $owner is malformed"),
    ];
    for (case, policy, owner, fault) in cases {
        let (r, leaf) = anchored_chain(store(), Subject::Public);
        r.put(&r.at(2), &[("p", "far")]);
        r.put(&r.at(3), &[("p", "near")]);
        let bad = BTreeMap::from([("$policy".to_string(), policy), ("$owner".to_string(), owner)]);
        r.exec.ctx.store.put_attrs(&r.at(1), &bad).expect("seed");
        for (what, lookup) in LOOKUPS {
            let got = lookup(&r, &leaf, &ForeignBufs::new()).expect("a malformed record is not an error");
            assert_eq!(got, None, "{what}, {case}");
        }
        {
            let _memo = AncestorMemoScope::open();
            for (holder, lookup) in [3, 2, 3].into_iter().flat_map(|h| LOOKUPS.map(|(_, l)| (h, l))) {
                let at = r.at(holder);
                let attrs = r.exec.ctx.store.get_attrs(&at).expect("holder");
                let what = format!("{case}, holder {holder}");
                let err = r.exec.ctx.nearest_marked_anchor(&at).map(|a| a.map(|(path, _)| path));
                assert_eq!(err.map_err(|e| e.to_string()), Err(fault.to_string()), "{what}: the walk");
                let allowed = r.exec.ctx.object_read_allowed_checked(&at, &attrs, &bob()).expect("no fault");
                assert!(!allowed, "{what}: the gate admitted");
                assert_eq!(lookup(&r, &leaf, &ForeignBufs::new()).expect("no fault"), None, "{what}: the lookup");
            }
        }
        r.put(&r.at(1), &[("$policy", &marked)]);
        for (what, lookup) in LOOKUPS {
            let got = lookup(&r, &leaf, &ForeignBufs::new()).expect("call");
            assert_eq!(got, Some(s("near")), "{what}, {case}: after the repair");
        }
    }
}

/// The nearer holder's gate reads (and may parse) the policy at `at(1)`; then that policy changes between
/// marked owner-only and unmarked, and the farther holder `at(2)` gets a value. A value read after the change
/// is judged by the changed policy, never by what was parsed before it.
fn a_policy_parsed_earlier_does_not_judge_a_record_read_later(store: &dyn Fn() -> Arc<dyn Store>) {
    for (what, lookup) in LOOKUPS {
        for (case, before_marked, after_marked) in
            [("unmarked to marked", false, true), ("marked to unmarked", true, false)]
        {
            let (r, leaf) = anchored_chain(store(), Subject::Prop("reader".into()));
            let policy = |marked: bool| policy_json(marked, if marked { "owner" } else { "public" });
            r.put(&r.at(1), &[("$policy", &policy(before_marked))]);
            r.put(&r.at(3), &[("p", "near"), ("reader", "nobody")]);
            let (anchor, far, inner) = (r.at(1), r.at(2), r.exec.ctx.store.clone());
            let (changed, far_new) =
                (record(&[("$policy", &policy(after_marked))]), record(&[("p", "secret"), ("reader", "bob")]));
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = fired.clone();
            r.fs.after_next_get_attrs(
                &anchor.clone(),
                Box::new(move || {
                    inner.put_attrs(&anchor, &changed).expect("change the policy");
                    inner.put_attrs(&far, &far_new).expect("write");
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }),
            );
            let start = r.fs.get_attrs_log().len();
            let got = lookup(&r, &leaf, &ForeignBufs::new()).expect("call");
            assert!(fired.load(std::sync::atomic::Ordering::SeqCst), "{what}, {case}: the policy was never read");
            // The first read of the farther holder is the nearer gate's walk, before the change.
            let reread = r.fs.get_attrs_log()[start..].iter().filter(|p| **p == r.at(2)).count() > 1;
            let want = (reread && !after_marked).then(|| s("secret"));
            assert_eq!(got, want, "{what}, {case} (farther holder read again: {reread})");
        }
    }
}

#[test]
fn a_malformed_ancestor_fails_closed_for_every_holder_mem() {
    a_malformed_ancestor_fails_closed_for_every_holder(&mem);
}

#[test]
fn a_policy_parsed_earlier_does_not_judge_a_record_read_later_mem() {
    a_policy_parsed_earlier_does_not_judge_a_record_read_later(&mem);
}

#[test]
fn a_later_call_sees_what_was_written_since_mem() {
    a_later_call_sees_what_was_written_since(&mem);
}

#[test]
fn an_anchor_read_earlier_does_not_judge_a_value_written_later_mem() {
    an_anchor_read_earlier_does_not_judge_a_value_written_later(&mem);
}

#[test]
fn a_holder_is_judged_by_an_anchor_read_after_it_mem() {
    a_holder_is_judged_by_an_anchor_read_after_it(&mem);
}

#[test]
fn a_buffered_ancestor_is_judged_on_its_buffer_mem() {
    a_buffered_ancestor_is_judged_on_its_buffer(&mem);
}

#[test]
fn a_fault_on_any_ancestor_fails_closed_mem() {
    a_fault_on_any_ancestor_fails_closed(&mem);
}

#[test]
fn a_deleted_ancestor_holds_nothing_for_the_frame_mem() {
    a_deleted_ancestor_holds_nothing_for_the_frame(&mem);
}

// ---- what a lookup holds ----

/// The record in the memo's entry for `path`, if the entry kept one.
fn memoised_record(path: &str) -> Option<crate::store::Attrs> {
    ANCESTOR_MEMO.with(|m| {
        let m = m.borrow();
        let (_, entry) = m.as_ref().expect("a scope is open").entries.get(path).expect("memoised");
        entry.record.as_deref().cloned()
    })
}

/// Distinct ancestor records the memo holds now; an anchor's is one record however it is reached.
fn live_records() -> usize {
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

impl Rig {
    /// The most ancestor records live at any store read of `call`, and how many reads were sampled.
    fn peak_live(&self, call: impl FnOnce(&Self)) -> (usize, usize) {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (peak, sampled) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (p, n) = (peak.clone(), sampled.clone());
        self.fs.on_each_get_attrs(Some(Arc::new(move || {
            p.fetch_max(live_records(), SeqCst);
            n.fetch_add(1, SeqCst);
        })));
        call(self);
        self.fs.on_each_get_attrs(None);
        (peak.load(SeqCst), sampled.load(SeqCst))
    }
}

/// At both depths, no more than `bound` ancestor records are live at once, whatever the depth.
fn assert_live_bounded(shape: &str, bound: usize, chain: &dyn Fn(usize) -> (Rig, String)) {
    let mut over = Vec::new();
    for (what, call) in [("get-at", get_at_case as Call), ("bound get", bound_get_case)] {
        for depth in [16, 32] {
            let (r, leaf) = chain(depth);
            let (peak, sampled) = r.peak_live(|r| call(r, &leaf));
            assert!(sampled >= depth - 1, "{shape}, {what}: only {sampled} reads sampled at depth {depth}");
            eprintln!("  {shape}, {what}: depth {depth} -> {peak} records live");
            if peak > bound {
                over.push(format!("{what}: {peak} records live at depth {depth}"));
            }
        }
    }
    assert!(over.is_empty(), "{shape}: want at most {bound} records live; {}", over.join("; "));
}

/// The gate reads nothing with inheritance off: the holder being judged, and at most the one just passed.
#[test]
fn records_of_judged_holders_are_released_without_policy_inheritance() {
    assert_live_bounded("inheritance off", 2, &|depth| {
        let (mut r, leaf) = refusing_chain(mem(), depth);
        r.exec.set_policy_inheritance(false);
        (r, leaf)
    });
}

/// Every ancestor is a marked anchor and none holds `p`: nothing walked past is needed again.
#[test]
fn records_of_passed_anchors_are_released() {
    assert_live_bounded("all anchors", 2, &|depth| {
        let r = rig(mem(), Subject::Owner);
        for i in 1..depth {
            r.put(&r.at(i), &[("$policy", &policy_json(true, "public"))]);
        }
        let leaf = r.at(depth);
        r.put(&leaf, &[("note", "n")]);
        (r, leaf)
    });
}

/// Holders between anchors four segments apart: a gate needs only the records from its holder to the anchor
/// (at most four), plus the one just passed.
#[test]
fn only_the_records_up_to_the_governing_anchor_are_live() {
    assert_live_bounded("anchored segments", 5, &|depth| {
        let r = rig(mem(), Subject::Owner);
        for i in 1..depth {
            if i % 4 == 1 {
                r.put(&r.at(i), &[("$policy", &policy_json(true, "public"))]);
            } else {
                r.put(&r.at(i), &[("p", "held")]);
            }
        }
        let leaf = r.at(depth);
        r.put(&leaf, &[("note", "n")]);
        (r, leaf)
    });
}

#[test]
fn a_governance_scope_under_an_outer_one_drops_nothing() {
    let (r, leaf) = mixed_chain();
    let _outer = AncestorMemoScope::open();
    let _inner = AncestorMemoScope::open_governance();
    assert_eq!(r.get_at(&leaf, &ForeignBufs::new()).expect("no fault"), None);
    for i in 1..=5 {
        assert!(memoised_record(&r.at(i)).is_some(), "{i}");
    }
    // The probe the bounds above rest on sees what is kept.
    assert!(live_records() >= 5, "{}", live_records());
}

/// A marked anchor at `at(1)`, an unmarked policy at `at(2)`, nothing at `at(3)`, and holders that refuse bob
/// at `at(4)` and `at(5)`.
fn mixed_chain() -> (Rig, String) {
    let r = rig(mem(), Subject::Owner);
    r.put(&r.at(1), &[("$policy", &policy_json(true, "public"))]);
    r.put(&r.at(2), &[("$policy", &policy_json(false, "public"))]);
    r.put(&r.at(4), &[("p", "held")]);
    r.put(&r.at(5), &[("p", "held")]);
    let leaf = r.at(6);
    r.put(&leaf, &[("note", "n")]);
    (r, leaf)
}

/// The replay floor reads a tombstone beside every ancestor its visitor is shown, absent ones included
/// (ADR-0158 D4), even after a lookup has let records go.
#[test]
fn the_governance_walk_visits_absent_and_stored_ancestors() {
    let (r, leaf) = mixed_chain();
    let _memo = AncestorMemoScope::open_governance();
    assert_eq!(r.get_at(&leaf, &ForeignBufs::new()).expect("no fault"), None, "every holder refuses bob");
    // Only an anchor's record is kept.
    for (i, kept) in [(1, true), (2, false), (3, false), (4, false), (5, false)] {
        assert_eq!(memoised_record(&r.at(i)).is_some(), kept, "{i}");
    }
    let mut seen = Vec::new();
    let mut visit = |at: &str, a: &crate::store::Attrs| seen.push((at.to_string(), a.contains_key("$policy")));
    r.exec.ctx.walk_governing_ancestors(&leaf, Some(&mut visit)).expect("walk");
    let want: Vec<_> = [(5, false), (4, false), (3, false), (2, true), (1, true)]
        .into_iter()
        .map(|(i, policied)| (r.at(i), policied))
        .collect();
    assert_eq!(seen, want);
}

// ---- guards: which holder answers ----

/// A malformed ancestor between two holders refuses the nearer one only: the farther one answers, as direct
/// reads of each holder do.
fn a_malformed_ancestor_between_holders_refuses_only_the_nearer(store: &dyn Fn() -> Arc<dyn Store>) {
    let marked = policy_json(true, "public");
    let cases: [(&str, serde_json::Value, serde_json::Value); 3] = [
        ("unparseable $policy", s("{not json"), s("alice")),
        ("non-string $policy", serde_json::Value::from(7), s("alice")),
        ("non-string $owner", s(&marked), serde_json::Value::from(7)),
    ];
    for (case, policy, owner) in cases {
        let r = rig(store(), Subject::Prop("reader".into()));
        r.put(&r.at(1), &[("$policy", &marked)]);
        r.put(&r.at(2), &[("p", "far"), ("reader", "bob")]);
        let bad = BTreeMap::from([("$policy".to_string(), policy), ("$owner".to_string(), owner)]);
        r.exec.ctx.store.put_attrs(&r.at(3), &bad).expect("seed");
        r.put(&r.at(4), &[("p", "near"), ("reader", "bob")]);
        let leaf = r.at(5);
        r.put(&leaf, &[("$policy", &policy_json(false, "public"))]);
        let none = ForeignBufs::new();
        assert_eq!(r.get_at(&r.at(4), &none).expect("call"), None, "{case}: a direct read of the nearer holder");
        assert_eq!(r.get_at(&r.at(2), &none).expect("call"), Some(s("far")), "{case}: of the farther one");
        for (what, lookup) in LOOKUPS {
            assert_eq!(lookup(&r, &leaf, &none).expect("call"), Some(s("far")), "{what}, {case}");
        }
    }
}

/// With inheritance off each ancestor is read once, and with no ancestor marked the answer is the one
/// inheritance gives.
fn inheritance_off_reads_once_and_answers_alike(store: &dyn Fn() -> Arc<dyn Store>) {
    const DEPTH: usize = 6;
    for (admits, want) in [(vec![1], Some("v1")), (vec![1, 4], Some("v4")), (vec![2], None), (vec![], None)] {
        for (what, lookup) in LOOKUPS {
            let answers = [false, true].map(|inherits| {
                let mut r = rig(store(), Subject::Prop("reader".into()));
                r.exec.set_policy_inheritance(inherits);
                for i in 1..DEPTH {
                    let (v, reader) = (format!("v{i}"), if admits.contains(&i) { "bob" } else { "nobody" });
                    // Unmarked, so each governs its own holder alone: `at(2)` refuses bob.
                    let policy = policy_json(false, if i == 2 { "owner" } else { "public" });
                    r.put(&r.at(i), &[("p", v.as_str()), ("reader", reader), ("$policy", &policy)]);
                }
                let leaf = r.at(DEPTH);
                // Each record states who reads it, so no read gate looks above for a list handed down.
                r.put(&leaf, &[("note", "n"), ("$policy", &policy_json(false, "public"))]);
                let before = r.fs.get_attrs_log().len();
                let got = lookup(&r, &leaf, &ForeignBufs::new()).expect("call");
                if !inherits {
                    let read = r.fs.get_attrs_log()[before..].to_vec();
                    let nearest = (1..DEPTH).rev().find(|i| want == Some(format!("v{i}").as_str())).unwrap_or(1);
                    for i in 1..DEPTH {
                        let times = read.iter().filter(|p| **p == r.at(i)).count();
                        assert_eq!(times, usize::from(i >= nearest), "{what}, {admits:?}: reads of ancestor {i}");
                    }
                }
                got
            });
            assert_eq!(answers, [want.map(s), want.map(s)], "{what}, {admits:?}: inheritance off, on");
        }
    }
}

/// Nested anchors, the nearest holders refusing: the lookup answers with the holder and value that direct
/// reads of each holder pick.
fn the_answer_matches_direct_reads_under_nested_anchors(store: &dyn Fn() -> Arc<dyn Store>) {
    const LEAF: usize = 13;
    // `at(4)` and `at(10)` anchor owner-only regions, `at(1)` and `at(7)` public ones.
    let cases: [(&[usize], Option<usize>); 6] = [
        (&[1], Some(1)),
        (&[2, 3], Some(3)),
        (&[11, 6, 4, 2], Some(2)),
        (&[12, 8, 3], Some(8)),
        (&[9, 8, 3], Some(9)),
        (&[11, 5], None),
    ];
    for (admits, holder) in cases {
        let r = rig(store(), Subject::Prop("reader".into()));
        for i in 1..LEAF {
            let (v, reader) = (format!("v{i}"), if admits.contains(&i) { "bob" } else { "nobody" });
            let policy = policy_json(true, if i == 4 || i == 10 { "owner" } else { "public" });
            let mut fields = vec![("p", v.as_str()), ("reader", reader)];
            if i % 3 == 1 {
                fields.push(("$policy", &policy));
            }
            r.put(&r.at(i), &fields);
        }
        let leaf = r.at(LEAF);
        r.put(&leaf, &[("$policy", &policy_json(false, "public"))]);
        let none = ForeignBufs::new();
        let direct = (1..LEAF).rev().find_map(|i| {
            let value = r.get_at(&r.at(i), &none).expect("direct read")?;
            Some((r.at(i), value))
        });
        assert_eq!(direct, holder.map(|i| (r.at(i), s(&format!("v{i}")))), "{admits:?}: direct reads");
        let attrs = r.exec.ctx.store.get_attrs(&leaf).expect("the bound record");
        let held = Held { foreign: &none, deleted_bound: None };
        let found = r.exec.ctx.inherit_candidate(&leaf, &attrs, &bob(), "p", held).expect("bound get");
        assert_eq!(found.expect("p is an inheritable declaration"), direct, "{admits:?}: bound get");
        assert_eq!(r.get_at(&leaf, &none).expect("get-at"), direct.map(|(_, v)| v), "{admits:?}: get-at");
    }
}

#[test]
fn a_malformed_ancestor_between_holders_refuses_only_the_nearer_mem() {
    a_malformed_ancestor_between_holders_refuses_only_the_nearer(&mem);
}

#[test]
fn inheritance_off_reads_once_and_answers_alike_mem() {
    inheritance_off_reads_once_and_answers_alike(&mem);
}

#[test]
fn the_answer_matches_direct_reads_under_nested_anchors_mem() {
    the_answer_matches_direct_reads_under_nested_anchors(&mem);
}

#[test]
fn which_holder_answers_over_the_filesystem_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs: Arc<dyn Store> = Arc::new(crate::store::FsStore::open(dir.path()).expect("FsStore"));
    let store = move || fs.clone();
    a_malformed_ancestor_between_holders_refuses_only_the_nearer(&store);
    inheritance_off_reads_once_and_answers_alike(&store);
    the_answer_matches_direct_reads_under_nested_anchors(&store);
    a_deleted_ancestor_holds_nothing_for_the_frame(&store);
}

#[cfg(feature = "postgres")]
mod pg {
    use super::*;

    fn pg_stores() -> Option<impl Fn() -> Arc<dyn Store>> {
        crate::pg::test_support::scratch_stores("iget", "inherit_get_reads_tests")
    }

    #[test]
    fn pg_sf_inherited_get_reads_are_linear() {
        let Some(store) = pg_stores() else { return };
        assert_linear("pg get-at", &store, [16, 32], &get_at_case);
        assert_linear("pg bound get", &store, [16, 32], &bound_get_case);
    }

    #[test]
    fn pg_sf_inherited_compare_reads_are_linear() {
        let Some(store) = pg_stores() else { return };
        assert_linear("pg set-at-if compare", &store, [16, 32], &write_check_case);
    }

    #[test]
    fn pg_sf_inherited_get_guards() {
        let Some(store) = pg_stores() else { return };
        a_later_call_sees_what_was_written_since(&store);
        an_anchor_read_earlier_does_not_judge_a_value_written_later(&store);
        a_holder_is_judged_by_an_anchor_read_after_it(&store);
        a_buffered_ancestor_is_judged_on_its_buffer(&store);
        a_fault_on_any_ancestor_fails_closed(&store);
        a_malformed_ancestor_fails_closed_for_every_holder(&store);
        a_policy_parsed_earlier_does_not_judge_a_record_read_later(&store);
        a_deleted_ancestor_holds_nothing_for_the_frame(&store);
        a_malformed_ancestor_between_holders_refuses_only_the_nearer(&store);
        inheritance_off_reads_once_and_answers_alike(&store);
        the_answer_matches_direct_reads_under_nested_anchors(&store);
    }
}
