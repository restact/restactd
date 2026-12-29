//! Every rule a new object's creation applies, against every channel that creates one: the write is answered
//! the same at a path with nothing stored and at a path holding an object the caller may neither read nor
//! write (ADR-0129, ADR-0201, ADR-0208).
//!
//! Every store: cargo test -p restactd --lib creation_rules
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// A rig is built by an await, which the entry API cannot hold.
#![allow(clippy::map_entry)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::ancestry_guard::{claim_detail, AncestryGuard};
use crate::policy::PropertyDef;
use crate::policy::{PropAcl, Subject};
use crate::store::Attrs;
use crate::tests::hidden_size_cap_tests::{capped_with, consenting, differ, leaves, untouched, Answer, Capped};
use crate::tests::http_tests::with_reown_policy;
use crate::tests::path_depth_tests::{have_probe, name, report, rig_with, scratch, spec, Rig, Verb, JSON};
use crate::tests::secret_seal_tests::MISMATCH;
use crate::wasm_exec::{NativeCtx, NativeHandler};
use crate::PropScope;

const TEXT: &str = "text/plain";
const HIDING: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
const CAUGHT: &str = "refused at the call: ";
const COUNT: u64 = 3;
const BYTES: &str = "bytes";
const MAX_FOREIGN: usize = 32;

// ---- the rules, in the order a creation applies them ------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Rule {
    Stateless,
    ForeignPaths,
    Depth,
    CreationGate,
    PolicyAuthority,
    WriteCheck,
    SecretsMount,
    Precondition,
    ConnectorBirth,
    MountBirth,
    Size,
    Count,
    AncestorGuard,
    Storage,
    StoreFault,
}

const EVERY_RULE: [Rule; 15] = [
    Rule::Stateless,
    Rule::ForeignPaths,
    Rule::Depth,
    Rule::CreationGate,
    Rule::PolicyAuthority,
    Rule::WriteCheck,
    Rule::SecretsMount,
    Rule::Precondition,
    Rule::ConnectorBirth,
    Rule::MountBirth,
    Rule::Size,
    Rule::Count,
    Rule::AncestorGuard,
    Rule::Storage,
    Rule::StoreFault,
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Chan {
    Put,
    BinPut,
    BoundSet,
    SetAt,
    SetAtIf,
    SetBytes,
    SetBytesAt,
    Seal,
    SetSubject,
    SetSubjectAt,
}

const EVERY_CHAN: [Chan; 10] = [
    Chan::Put,
    Chan::BinPut,
    Chan::BoundSet,
    Chan::SetAt,
    Chan::SetAtIf,
    Chan::SetBytes,
    Chan::SetBytesAt,
    Chan::Seal,
    Chan::SetSubject,
    Chan::SetSubjectAt,
];

impl Chan {
    /// Default, and atomic where the channel has its own path under it.
    fn modes(self) -> &'static [bool] {
        match self {
            // A compare-and-swap is not admitted under atomic invocation.
            Chan::Put | Chan::BinPut | Chan::Seal | Chan::SetAtIf => &[false],
            Chan::BoundSet
            | Chan::SetAt
            | Chan::SetBytes
            | Chan::SetBytesAt
            | Chan::SetSubject
            | Chan::SetSubjectAt => &[false, true],
        }
    }

    fn guest(self) -> bool {
        matches!(self, Chan::SetAtIf | Chan::SetBytes | Chan::SetBytesAt)
    }

    /// A write of an object other than the one the verb is bound to.
    fn foreign(self) -> bool {
        matches!(self, Chan::SetAt | Chan::SetAtIf | Chan::SetBytesAt | Chan::SetSubjectAt)
    }

    fn in_a_verb(self) -> bool {
        !matches!(self, Chan::Put | Chan::BinPut | Chan::Seal)
    }

    /// A write the invocation holds until commit.
    fn held(self, atomic: bool) -> bool {
        match self {
            Chan::BoundSet | Chan::SetBytes | Chan::SetSubject => true,
            Chan::SetAt | Chan::SetBytesAt | Chan::SetSubjectAt => atomic,
            Chan::Put | Chan::BinPut | Chan::Seal | Chan::SetAtIf => false,
        }
    }
}

/// Whether breaking `rule` alone is something this channel can meet; if not, why.
fn reach(rule: Rule, chan: Chan, atomic: bool) -> Result<(), &'static str> {
    use Chan::*;
    match rule {
        Rule::Stateless | Rule::Depth | Rule::CreationGate | Rule::Count | Rule::AncestorGuard | Rule::StoreFault => {
            Ok(())
        }
        Rule::ForeignPaths => match (chan.foreign(), atomic) {
            (true, true) => Ok(()),
            _ => Err("only an atomic write of another object is counted against the frame's foreign paths"),
        },
        Rule::PolicyAuthority => match chan {
            Put | Seal => Ok(()),
            BinPut | BoundSet | SetAt | SetAtIf | SetBytes | SetBytesAt | SetSubject | SetSubjectAt => {
                Err("the write carries no '$policy'")
            }
        },
        Rule::WriteCheck => match chan {
            Put | BoundSet | SetAt | SetAtIf | Seal | SetSubject | SetSubjectAt => Ok(()),
            BinPut | SetBytes | SetBytesAt => Err("a binary value is no declared property"),
        },
        Rule::SecretsMount => match (chan, chan.held(atomic)) {
            (BoundSet | SetAt | SetSubject | SetSubjectAt, true) => Ok(()),
            _ => Err("only a held property write is refused on the mount for being held"),
        },
        Rule::Precondition => match chan {
            Put | BinPut | SetAtIf | Seal => Ok(()),
            BoundSet | SetAt | SetBytes | SetBytesAt | SetSubject | SetSubjectAt => {
                Err("the write has no precondition")
            }
        },
        Rule::ConnectorBirth => match chan {
            Seal => Err("a sealed reference is born owner-only, which the rule accepts"),
            Put | BinPut | BoundSet | SetAt | SetAtIf | SetBytes | SetBytesAt | SetSubject | SetSubjectAt => Ok(()),
        },
        Rule::MountBirth => match chan {
            Put => Ok(()),
            BinPut | BoundSet | SetAt | SetAtIf | SetBytes | SetBytesAt | Seal | SetSubject | SetSubjectAt => {
                Err("only a write carrying its own '$policy' can ask for a broader birth policy")
            }
        },
        Rule::Size => match chan {
            Put | BinPut | BoundSet | SetAt | SetAtIf | SetBytes | SetBytesAt | SetSubject | SetSubjectAt => Ok(()),
            Seal => Err("a sealed reference has a fixed shape"),
        },
        Rule::Storage => match chan {
            BinPut | SetBytes | SetBytesAt => Ok(()),
            Put | BoundSet | SetAt | SetAtIf | Seal | SetSubject | SetSubjectAt => Err("the write stores no bytes"),
        },
    }
}

enum Text {
    Is(String),
    Has(&'static str),
}

struct Expect {
    status: u16,
    code: &'static str,
    detail: Text,
}

/// What `rule` answers where nothing is stored, the path written `{p}` and the anchor `root`.
fn expected(rule: Rule, chan: Chan, path: &str, root: &str) -> Expect {
    let is = |status, code, detail: String| Expect { status, code, detail: Text::Is(detail) };
    let has = |status, code, detail| Expect { status, code, detail: Text::Has(detail) };
    match rule {
        Rule::Stateless => is(403, "forbidden", "outside this request's write scope".into()),
        Rule::ForeignPaths => {
            is(413, "object-too-large", "an invocation may write at most 32 distinct foreign objects".into())
        }
        Rule::Depth => {
            let status = if matches!(chan, Chan::Put | Chan::BinPut | Chan::Seal) { 400 } else { 422 };
            is(status, "invalid-input", "a new object's path may have at most 32 segments".into())
        }
        Rule::CreationGate => is(403, "forbidden", format!("may not create objects under governed prefix '{root}'")),
        Rule::PolicyAuthority => is(
            403,
            "forbidden",
            format!("writing '$policy' on '{{p}}' requires the owner of governing anchor '{root}'"),
        ),
        Rule::WriteCheck => {
            let property = if chan == Chan::Seal { "version" } else { "k" };
            is(403, "forbidden", format!("may not write property '{property}'"))
        }
        Rule::SecretsMount => is(
            403,
            "forbidden",
            "'{p}' is on the secrets mount and is born only through the 'seal' verb or a data-plane write".into(),
        ),
        Rule::Precondition => match chan {
            Chan::Seal => is(412, "precondition-failed", MISMATCH.into()),
            _ => has(412, "precondition-failed", ""),
        },
        Rule::ConnectorBirth => has(422, "connector-birth-ungoverned", "must be born governed"),
        Rule::MountBirth => {
            is(400, "invalid-input", "a secret reference is born owner-only; widen its policy after creating it".into())
        }
        Rule::Size => has(413, "object-too-large", "object data is"),
        Rule::Count => has(429, "quota", "objects"),
        Rule::AncestorGuard => is(409, "ancestor-claim", claim_detail(path).replace(path, "{p}")),
        Rule::Storage => has(429, "quota", "storage"),
        Rule::StoreFault => has(503, "unavailable", ""),
    }
}

// ---- what a cell sets up -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Anchor {
    None,
    /// Its owner alone creates below it.
    Closed,
    /// Anyone creates below it; its owner alone sets a '$policy' there.
    Open,
}

/// The rig a set of broken rules needs; one is built per distinct setup and store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Setup {
    atomic: bool,
    deep: bool,
    anchor: Anchor,
    connector: bool,
    mount: bool,
    owned_property: bool,
    objects: Option<u64>,
    storage: Option<u64>,
    guard: bool,
    fault: bool,
}

/// What the request itself does wrong.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Wrong {
    scope: bool,
    foreign: bool,
    policy: Option<&'static str>,
    stale: bool,
    big: bool,
    /// Not wrong: the swap expects the stored value, or the frame writes the object a second time.
    current: bool,
    twice: bool,
    /// Not wrong: the frame's write is made three times over, caught.
    thrice: bool,
}

fn setup_for(broken: &[Rule], atomic: bool) -> (Setup, Wrong) {
    let mut s = Setup {
        atomic,
        deep: false,
        anchor: Anchor::None,
        connector: false,
        mount: false,
        owned_property: false,
        objects: None,
        storage: None,
        guard: false,
        fault: false,
    };
    let mut w = Wrong::default();
    for &rule in broken {
        match rule {
            Rule::Stateless => w.scope = true,
            Rule::ForeignPaths => w.foreign = true,
            Rule::Depth => s.deep = true,
            Rule::CreationGate => s.anchor = Anchor::Closed,
            Rule::PolicyAuthority => {
                if s.anchor == Anchor::None {
                    s.anchor = Anchor::Open;
                }
                w.policy.get_or_insert(r#"{"read":["owner"]}"#);
            }
            Rule::WriteCheck => s.owned_property = true,
            Rule::SecretsMount => s.mount = true,
            Rule::Precondition => w.stale = true,
            Rule::ConnectorBirth => s.connector = true,
            Rule::MountBirth => {
                s.mount = true;
                w.policy = Some(r#"{"read":["public"]}"#);
            }
            Rule::Size => w.big = true,
            Rule::Count => s.objects = Some(COUNT),
            Rule::AncestorGuard => s.guard = true,
            Rule::Storage => s.storage = Some(1),
            Rule::StoreFault => {
                s.fault = true;
                s.objects = s.objects.or(Some(100));
            }
        }
    }
    (s, w)
}

// ---- the rig ------------------------------------------------------------------------------------------

/// Writes the input's `value` (or the caller's subject) to the property `name`, after `first`; answers with the
/// write's own refusal, or with `catch` goes on and reports its code.
fn writer() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input: Value = serde_json::from_slice(ctx.input()).expect("input");
        for p in input["first"].as_array().into_iter().flatten() {
            ctx.set_value_at(p.as_str().expect("path"), "other", &json!("v"))?;
        }
        let value = &input["value"];
        let path = || input["path"].as_str().expect("path");
        let single = [input["name"].clone()];
        let names = input["names"].as_array().map_or(&single[..], |v| v);
        let mut answers = Vec::new();
        for n in names {
            let n = n.as_str().unwrap_or("k");
            let wrote = match input["op"].as_str() {
                Some("set") => ctx.set_value(n, value),
                Some("set-at") => ctx.set_value_at(path(), n, value),
                Some("set-subject") => ctx.set_subject(n),
                Some("set-subject-at") => ctx.set_subject_at(path(), n),
                other => panic!("unknown op {other:?}"),
            };
            match wrote {
                Err(e) if input["catch"] == true => answers.push(format!("{CAUGHT}{}", e.code)),
                done => {
                    done?;
                    answers.push("ok".to_string());
                }
            }
        }
        Ok(answers.join(",").into_bytes())
    })
}

struct World {
    r: Rig,
    setup: Setup,
    /// Where the targets live: their verbs are registered one segment below.
    base: String,
    root: String,
    home: String,
    token: String,
    _scratch: [crate::tests::grants_tests::Scratch; 3],
}

async fn world(c: &Capped, setup: Setup, wasm: Option<&[u8]>) -> World {
    let (root, home, who) = (name("cr"), name("hm"), name("bob"));
    let base = if setup.deep { format!("{root}{}", "/d".repeat(31)) } else { root.clone() };
    let mount = format!("{base}/{{name}}");
    let r = rig_with(
        c.store.clone(),
        setup.atomic,
        setup.mount.then_some(mount.as_str()),
        setup.connector.then_some(base.as_str()),
        |exec| {
            if setup.guard {
                exec.set_ancestry_guard(AncestryGuard::Objects);
            }
            if setup.mount {
                exec.pin_secret_seal(&mount);
            }
        },
    );
    let mut target = spec(&r.owner);
    if setup.owned_property {
        let owned = |name: &str| PropertyDef {
            name: name.into(),
            scope: PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Sub("nobody".into())] },
        };
        // A sealed reference writes `version`.
        target.data_properties = vec![owned("k"), owned("version")];
    }
    r.exec.register_native_verb(&format!("{base}/{{id}}:nat"), target, writer());
    r.exec.register_native_verb(&format!("{home}/{{id}}:nat"), spec(&r.owner), writer());
    if let Some(w) = wasm {
        Verb::Guest(w).deploy_as(&r, &format!("{base}/{{id}}"), "run", spec(&r.owner)).await;
        Verb::Guest(w).deploy_as(&r, &format!("{home}/{{id}}"), "run", spec(&r.owner)).await;
    }
    if setup.anchor != Anchor::None {
        let write = if setup.anchor == Anchor::Closed { "owner" } else { "public" };
        let policy = format!(r#"{{"inherit":true,"read":["public"],"write":["{write}"],"delete":["owner"]}}"#);
        let row = Attrs::from([
            ("$owner".to_string(), Value::from(r.owner.clone())),
            ("$policy".to_string(), Value::from(policy)),
        ]);
        r.st.store.put_attrs(&root, &row).expect("seed the anchor");
    }
    let scratches = [scratch(&c.b, &root), scratch(&c.b, &home), scratch(&c.b, &who)];
    if setup.objects == Some(COUNT) {
        for i in 0..COUNT {
            let row = Attrs::from([("$owner".to_string(), Value::from(who.clone()))]);
            r.st.store.put_attrs(&format!("{who}/{i}"), &row).expect("fill the count");
        }
    }
    if setup.fault {
        r.fault.fail_object_count();
    }
    World { token: consenting(&who), r, setup, base, root, home, _scratch: scratches }
}

static FRESH: AtomicUsize = AtomicUsize::new(0);

impl World {
    /// The paths of one cell: nothing stored, and a row holding `policy`. Under the guard each has another
    /// owner's object below it.
    fn pair(&self, policy: &str) -> (String, String, Attrs) {
        let [absent, owned, _] = leaves(&self.base);
        // An owner per pair, so the seeded rows stay under an object cap.
        let holder = name(&self.r.owner);
        let row = Attrs::from([
            ("h".to_string(), Value::from("v")),
            ("$owner".to_string(), Value::from(holder.clone())),
            ("$policy".to_string(), Value::from(policy)),
        ]);
        self.r.st.store.put_attrs(&owned, &row).expect("seed the hidden row");
        if self.setup.guard {
            let other = Attrs::from([("$owner".to_string(), Value::from(holder))]);
            for p in [&absent, &owned] {
                self.r.st.store.put_attrs(&format!("{p}/below"), &other).expect("seed below");
            }
        }
        (absent, owned, row)
    }

    /// Sends the channel's write of `path` as the caller, writing `path` as `{p}` in the answer.
    async fn send(&self, chan: Chan, path: &str, wrong: Wrong, catch: bool) -> Answer {
        let value = "v".repeat(if wrong.big { 1_100_000 } else { 1 });
        // A binary write is sized with its reference, which holds the content type.
        let media = if wrong.big { format!("{TEXT};a={value}") } else { TEXT.to_string() };
        let first: Vec<String> = if wrong.foreign {
            let n = FRESH.fetch_add(1, Ordering::SeqCst);
            (0..MAX_FOREIGN).map(|i| format!("{}/f{n}-{i}", self.home)).collect()
        } else {
            Vec::new()
        };
        let at = if chan.foreign() { format!("{}/x", self.home) } else { path.to_string() };
        let native = |op: &str| {
            let mut input = json!({ "op": op, "path": path, "value": value, "first": first, "catch": catch });
            // A subject write has a fixed value, so only its property name can be large.
            if wrong.big && op.starts_with("set-subject") {
                input["name"] = Value::from(value.clone());
            }
            if wrong.twice {
                input["names"] = json!(["k", "second"]);
            }
            if wrong.thrice {
                input["names"] = json!(["a", "b", "c"]);
            }
            ("POST", format!("/act/{at}:nat"), JSON, input.to_string())
        };
        let guest = |line: String| {
            let mut lines: Vec<String> = first.iter().map(|p| format!("setat {p} other v")).collect();
            lines.push(line.clone());
            if wrong.twice {
                lines.push(line);
            }
            let body = if catch || wrong.foreign || wrong.twice {
                format!("multi\n{}", lines.join("\n"))
            } else {
                lines.remove(0)
            };
            ("POST", format!("/act/{at}:run"), TEXT, body)
        };
        let (method, uri, ctype, body) = match chan {
            Chan::Put => {
                let mut body = json!({ "k": value });
                if let Some(p) = wrong.policy {
                    body["$policy"] = serde_json::from_str(p).expect("a policy");
                }
                ("PUT", format!("/act/{path}"), JSON, body.to_string())
            }
            Chan::BinPut => ("PUT", format!("/act/{path}"), media.as_str(), BYTES.to_string()),
            Chan::BoundSet => native("set"),
            Chan::SetAt => native("set-at"),
            Chan::SetSubject => native("set-subject"),
            Chan::SetSubjectAt => native("set-subject-at"),
            Chan::SetAtIf => {
                let expect = match (wrong.stale, wrong.current) {
                    (true, _) => "t:zz",
                    (_, true) => "t:v",
                    _ => "-",
                };
                guest(format!("cas {path} k \"{value}\" {expect}"))
            }
            Chan::SetBytes => guest(format!("setbytes {media} {BYTES}")),
            Chan::SetBytesAt => guest(format!("setbytesat {path} {media} {BYTES}")),
            Chan::Seal => {
                let mut body = json!({ "value": "s" });
                if wrong.stale {
                    body["ifVersion"] = Value::from("9");
                }
                ("POST", format!("/act/{path}:seal"), JSON, body.to_string())
            }
        };
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(axum::http::header::CONTENT_TYPE, ctype);
        if wrong.scope {
            req = req.header("restact-write-scope", "none");
        }
        if wrong.stale && matches!(chan, Chan::Put | Chan::BinPut) {
            req = req.header(axum::http::header::IF_MATCH, "\"x\"");
        }
        let req = req.body(axum::body::Body::from(body)).expect("request");
        let resp = tower::ServiceExt::oneshot(crate::grants::test_router(&self.r.st), req).await.expect("response");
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
}

/// How a refusal shows in an answer.
#[derive(Clone, Copy)]
enum Shape {
    Problem,
    /// A native verb that handled it reports the code.
    Handled,
    /// The probe reports the code and the detail on a line of its answer.
    Line,
}

/// Why `got`, the answer where nothing is stored, is not `want`.
fn unexpected(want: &Expect, got: &Answer, shape: Shape) -> Option<String> {
    let says = |d: &str| match &want.detail {
        Text::Is(t) => d == t,
        Text::Has(t) => d.contains(t),
    };
    let ok = match shape {
        Shape::Problem => {
            let v: Value = serde_json::from_str(&got.body).unwrap_or(Value::Null);
            got.status == want.status
                && v["restact_code"] == want.code
                && says(v["detail"].as_str().unwrap_or_default())
        }
        Shape::Handled => got.status == 200 && got.body == format!("{CAUGHT}{}", want.code),
        Shape::Line => {
            let last = got.body.lines().last().unwrap_or_default();
            got.status == 200 && last.strip_prefix(&format!("ERR:{}:", want.code)).is_some_and(says)
        }
    };
    let detail = match &want.detail {
        Text::Is(t) => t.as_str(),
        Text::Has(t) => t,
    };
    (!ok).then(|| format!("wanted {} {} '{detail}', got {}", want.status, want.code, got.brief()))
}

/// One cell: `broken` broken together, the first of them answering.
async fn cell(w: &World, chan: Chan, broken: &[Rule], wrong: Wrong, catch: bool, label: &str, out: &mut Vec<String>) {
    let (absent, owned, row) = w.pair(HIDING);
    let what = format!("{label} {chan:?} {broken:?} caught={catch}");
    let free = w.send(chan, &absent, wrong, catch).await;
    // A bound write meets the mount's refusal before the declared write rules.
    let first = match broken {
        [Rule::WriteCheck, Rule::SecretsMount] if matches!(chan, Chan::BoundSet | Chan::SetSubject) => broken[1],
        _ => broken[0],
    };
    let want = expected(first, chan, &absent, &w.root);
    // A declared-`acl` refusal ends the call, so a verb that catches it still answers the problem body.
    let goes_on = first != Rule::WriteCheck && (catch || (wrong.foreign && chan.guest()));
    let shape = match (chan.guest(), goes_on) {
        (_, false) => Shape::Problem,
        (false, true) => Shape::Handled,
        (true, true) => Shape::Line,
    };
    if let Some(why) = unexpected(&want, &free, shape) {
        out.push(format!("{what}, nothing stored: {why}"));
    }
    let got = w.send(chan, &owned, wrong, catch).await;
    differ(&what, "hidden", &free, &got, out);
    if !w.r.stored(&absent).is_empty() {
        out.push(format!("{what}: stored at the empty path"));
    }
    untouched(&w.r, &what, &owned, &row, out);
}

type Plan = (Chan, bool, Vec<Rule>);

/// Runs every plan on every store, sharing one rig among those that set up the same way.
async fn run(plans: Vec<Plan>) {
    let wasm = have_probe();
    let mut caps: Vec<(Option<u64>, Option<u64>)> = Vec::new();
    for (_, atomic, broken) in &plans {
        let (s, _) = setup_for(broken, *atomic);
        if !caps.contains(&(s.objects, s.storage)) {
            caps.push((s.objects, s.storage));
        }
    }
    let mut failures = Vec::new();
    for (objects, storage) in caps {
        for c in capped_with(objects, storage) {
            let mut worlds: HashMap<Setup, World> = HashMap::new();
            for (chan, atomic, broken) in &plans {
                let (setup, wrong) = setup_for(broken, *atomic);
                let setup = Setup { mount: setup.mount || *chan == Chan::Seal, ..setup };
                if (setup.objects, setup.storage) != (objects, storage) || (chan.guest() && wasm.is_none()) {
                    continue;
                }
                if !worlds.contains_key(&setup) {
                    worlds.insert(setup, world(&c, setup, wasm.as_deref()).await);
                }
                let w = &worlds[&setup];
                let label = format!("[{} atomic={atomic}]", c.b.name);
                cell(w, *chan, broken, wrong, false, &label, &mut failures).await;
                // A probe's foreign-path cell already reports its refusal as a line.
                if chan.in_a_verb() && !(wrong.foreign && (chan.guest() || wrong.scope)) {
                    cell(w, *chan, broken, wrong, true, &label, &mut failures).await;
                }
            }
        }
    }
    report(failures);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_creation_rule_answers_alike() {
    let mut plans = Vec::new();
    for chan in EVERY_CHAN {
        for &atomic in chan.modes() {
            for rule in EVERY_RULE {
                if reach(rule, chan, atomic).is_ok() {
                    plans.push((chan, atomic, vec![rule]));
                }
            }
        }
    }
    run(plans).await;
}

/// Each pair of rules that are neighbours for a channel, broken together: the earlier one answers.
#[tokio::test(flavor = "multi_thread")]
async fn neighbouring_creation_rules_are_answered_in_order() {
    let mut plans = Vec::new();
    for chan in EVERY_CHAN {
        for &atomic in chan.modes() {
            // A store fault is the count read failing, not a position in the order.
            let reached: Vec<Rule> =
                EVERY_RULE.into_iter().filter(|r| *r != Rule::StoreFault && reach(*r, chan, atomic).is_ok()).collect();
            plans.extend(reached.windows(2).map(|p| (chan, atomic, p.to_vec())));
        }
    }
    run(plans).await;
}

/// Nothing broken: the empty path creates, the hidden one is not found and nothing is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_breaks_no_rule_creates_or_is_not_found() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped_with(None, None) {
        let mut worlds: HashMap<Setup, World> = HashMap::new();
        for chan in EVERY_CHAN {
            for &atomic in chan.modes() {
                if chan.guest() && wasm.is_none() {
                    continue;
                }
                for guard in [false, true] {
                    let (mut setup, wrong) = setup_for(&[], atomic);
                    setup.guard = guard;
                    setup.mount = chan == Chan::Seal;
                    if !worlds.contains_key(&setup) {
                        worlds.insert(setup, world(&c, setup, wasm.as_deref()).await);
                    }
                    let w = &worlds[&setup];
                    let what = format!("[{} atomic={atomic} guard={guard}] {chan:?}", c.b.name);
                    // Nothing below either path, so the guard admits it.
                    let [absent, owned, _] = leaves(&w.base);
                    let row = Attrs::from([
                        ("$owner".to_string(), Value::from(w.r.owner.clone())),
                        ("$policy".to_string(), Value::from(HIDING)),
                    ]);
                    w.r.st.store.put_attrs(&owned, &row).expect("seed the hidden row");
                    let free = w.send(chan, &absent, wrong, false).await;
                    if !free.ok() || w.r.stored(&absent).is_empty() {
                        failures.push(format!("{what}: the empty path did not create: {}", free.brief()));
                    }
                    let got = w.send(chan, &owned, wrong, false).await;
                    if got.status != 404 {
                        failures.push(format!("{what}: the hidden path answered {}", got.brief()));
                    }
                    untouched(&w.r, &what, &owned, &row, &mut failures);
                }
            }
        }
    }
    report(failures);
}

/// A caller who may read the object and not write it is told so, whatever else the write breaks.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_who_may_not_write_keeps_the_forbidden() {
    const READABLE: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped_with(None, None) {
        let mut worlds: HashMap<Setup, World> = HashMap::new();
        for chan in EVERY_CHAN {
            for &atomic in chan.modes() {
                for rule in EVERY_RULE {
                    // The foreign-path cap is met before the object is looked at; the others need capped stores.
                    let left = matches!(rule, Rule::ForeignPaths | Rule::Count | Rule::Storage | Rule::StoreFault);
                    if left || reach(rule, chan, atomic).is_err() || (chan.guest() && wasm.is_none()) {
                        continue;
                    }
                    let (mut setup, wrong) = setup_for(&[rule], atomic);
                    setup.mount |= chan == Chan::Seal;
                    if !worlds.contains_key(&setup) {
                        worlds.insert(setup, world(&c, setup, wasm.as_deref()).await);
                    }
                    let w = &worlds[&setup];
                    let what = format!("[{} atomic={atomic}] {chan:?} {rule:?}", c.b.name);
                    let (_, owned, row) = w.pair(READABLE);
                    let got = w.send(chan, &owned, wrong, false).await;
                    if got.status != 403 || !got.body.contains("\"restact_code\":\"forbidden\"") {
                        failures.push(format!("{what}: {}", got.brief()));
                    }
                    untouched(&w.r, &what, &owned, &row, &mut failures);
                }
            }
        }
    }
    report(failures);
}

// ---- what an allowed write reads ---------------------------------------------------------------------

/// The store reads of one request: every read of a path, the owner-count reads and the guard's walks.
fn reads_of(w: &World, path: &str, before: (usize, usize)) -> String {
    let reads: Vec<String> =
        w.r.fault
            .recorded_reads()
            .into_iter()
            .map(|(op, p, _)| {
                let p = p.replace(path, "{p}").replace(&w.base, "{base}").replace(&w.home, "{home}");
                format!("{op} {p}")
            })
            .collect();
    let (counts, walks) = (w.r.fault.object_count_reads() - before.0, w.r.fault.probes() - before.1);
    format!("counts={counts} walks={walks} [{}]", reads.join(", "))
}

async fn observe(w: &World, chan: Chan, path: &str, wrong: Wrong) -> (Answer, String) {
    let before = (w.r.fault.object_count_reads(), w.r.fault.probes());
    w.r.fault.record_reads();
    let got = w.send(chan, path, wrong, false).await;
    (got, reads_of(w, path, before))
}

/// A create, an update and a second write of the pending object in one frame each read what they read here.
#[tokio::test(flavor = "multi_thread")]
async fn an_allowed_write_reads_no_more_than_it_needs() {
    let wasm = have_probe();
    let mut seen = Vec::new();
    for c in capped_with(Some(100), None).into_iter().filter(|c| c.b.name == "mem") {
        let mut worlds: HashMap<Setup, World> = HashMap::new();
        for chan in EVERY_CHAN {
            for &atomic in chan.modes() {
                if chan.guest() && wasm.is_none() {
                    continue;
                }
                let (mut setup, _) = setup_for(&[], atomic);
                (setup.guard, setup.objects, setup.mount) = (true, Some(100), chan == Chan::Seal);
                if !worlds.contains_key(&setup) {
                    worlds.insert(setup, world(&c, setup, wasm.as_deref()).await);
                }
                let w = &worlds[&setup];
                let [created, twice, _] = leaves(&w.base);
                let update = Wrong { current: true, ..Wrong::default() };
                let mut steps = vec![("create", created.clone(), Wrong::default()), ("update", created, update)];
                if matches!(chan, Chan::BoundSet | Chan::SetAt | Chan::SetBytes | Chan::SetBytesAt) {
                    steps.push(("twice", twice, Wrong { twice: true, ..Wrong::default() }));
                }
                for (step, path, wrong) in steps {
                    let (got, reads) = observe(w, chan, &path, wrong).await;
                    assert!(got.ok() && !got.body.contains("ERR:"), "{chan:?} atomic={atomic} {step}: {}", got.brief());
                    seen.push(format!("{chan:?} atomic={atomic} {step}: {reads}"));
                }
            }
        }
    }
    let want: Vec<&str> = READS.lines().filter(|l| !l.is_empty()).filter(|l| wasm.is_some() || !is_guest(l)).collect();
    assert_eq!(seen, want, "\n{}", seen.join("\n"));
}

fn is_guest(line: &str) -> bool {
    ["SetAtIf ", "SetBytes ", "SetBytesAt "].iter().any(|c| line.starts_with(c))
}

// A creation with no `$policy` asks for the folder above once more in each locked pass, to hold the one its
// delete would then meet (ADR-0226 D5).
const READS: &str = "\
Put atomic=false create: counts=1 walks=1 [get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
Put atomic=false update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}]\n\
BinPut atomic=false create: counts=1 walks=1 [get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}]\n\
BinPut atomic=false update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}]\n\
BoundSet atomic=false create: counts=2 walks=2 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}]\n\
BoundSet atomic=false update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
BoundSet atomic=false twice: counts=2 walks=2 [get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}]\n\
BoundSet atomic=true create: counts=3 walks=3 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
BoundSet atomic=true update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
BoundSet atomic=true twice: counts=3 walks=3 [get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetAt atomic=false create: counts=1 walks=1 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetAt atomic=false update: counts=0 walks=0 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}]\n\
SetAt atomic=false twice: counts=1 walks=1 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetAt atomic=true create: counts=3 walks=3 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetAt atomic=true update: counts=0 walks=0 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetAt atomic=true twice: counts=3 walks=3 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetAtIf atomic=false create: counts=1 walks=1 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetAtIf atomic=false update: counts=0 walks=0 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetBytes atomic=false create: counts=2 walks=2 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}]\n\
SetBytes atomic=false update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetBytes atomic=false twice: counts=2 walks=2 [get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}]\n\
SetBytes atomic=true create: counts=3 walks=3 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetBytes atomic=true update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetBytes atomic=true twice: counts=3 walks=3 [get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetBytesAt atomic=false create: counts=1 walks=1 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}]\n\
SetBytesAt atomic=false update: counts=0 walks=0 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}]\n\
SetBytesAt atomic=false twice: counts=1 walks=1 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetBytesAt atomic=true create: counts=3 walks=3 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetBytesAt atomic=true update: counts=0 walks=0 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetBytesAt atomic=true twice: counts=3 walks=3 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
Seal atomic=false create: counts=1 walks=1 [get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
Seal atomic=false update: counts=0 walks=0 [get_attrs {p}]\n\
SetSubject atomic=false create: counts=2 walks=2 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}]\n\
SetSubject atomic=false update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetSubject atomic=true create: counts=3 walks=3 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetSubject atomic=true update: counts=0 walks=0 [get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
SetSubjectAt atomic=false create: counts=1 walks=1 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetSubjectAt atomic=false update: counts=0 walks=0 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}]\n\
SetSubjectAt atomic=true create: counts=3 walks=3 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}, get_attrs {p}, get_attrs {base}, get_attrs {base}, get_attrs {base}]\n\
SetSubjectAt atomic=true update: counts=0 walks=0 [get_attrs {home}/x, get_attrs {p}, get_attrs {base}, get_attrs {p}, get_attrs {base}]\n\
";

// ---- one walk, the operator exemption, the check limit and the deadline ------------------------------

fn guarded(atomic: bool) -> Setup {
    let (mut setup, _) = setup_for(&[Rule::AncestorGuard], atomic);
    setup.guard = true;
    setup
}

/// Three refused writes of one object in one frame cost one guard walk, hidden object or none.
#[tokio::test(flavor = "multi_thread")]
async fn refused_writes_of_one_object_walk_the_guard_once() {
    let mut failures = Vec::new();
    for c in capped_with(None, None) {
        // A direct write of another object keeps nothing between calls.
        for (atomic, chan) in [(false, Chan::BoundSet), (true, Chan::BoundSet), (true, Chan::SetAt)] {
            let w = world(&c, guarded(atomic), None).await;
            let (absent, owned, row) = w.pair(HIDING);
            let wrong = Wrong { thrice: true, ..Wrong::default() };
            let mut walks = Vec::new();
            let mut answers = Vec::new();
            for path in [&absent, &owned] {
                let before = w.r.fault.probes();
                answers.push(w.send(chan, path, wrong, true).await);
                walks.push(w.r.fault.probes() - before);
            }
            let what = format!("[{} {chan:?} atomic={atomic}]", c.b.name);
            let want = vec![format!("{CAUGHT}ancestor-claim"); 3].join(",");
            if answers[0].body != want || walks[0] != 1 {
                failures.push(format!("{what}: empty: {} walks, {}", walks[0], answers[0].brief()));
            }
            differ(&what, "hidden", &answers[0], &answers[1], &mut failures);
            if walks[1] != walks[0] {
                failures.push(format!("{what}: walks {} at the empty path, {} at the hidden", walks[0], walks[1]));
            }
            untouched(&w.r, &what, &owned, &row, &mut failures);
        }
    }
    report(failures);
}

/// An operator exemption admits the empty path and says so; at a hidden object nothing is admitted or said.
#[tokio::test(flavor = "multi_thread")]
async fn an_exempt_request_at_a_hidden_object_admits_and_logs_nothing() {
    let mut failures = Vec::new();
    for c in capped_with(None, None) {
        let mut w = world(&c, guarded(false), None).await;
        let operator = name("op");
        w.r.st = with_reown_policy(w.r.st, &[&format!("sub:{operator}")]);
        w.token = consenting(&operator);
        let (absent, owned, row) = w.pair(HIDING);
        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
            tracing_subscriber::registry(),
            layer.clone(),
        ));
        let exempted = |path: &str| {
            let lines = layer.events();
            let lines = lines.iter().filter_map(|e| e.fields.get("message"));
            lines.filter(|m| m.starts_with("ancestor-claim: exempt create of") && m.contains(path)).count()
        };
        let what = format!("[{}]", c.b.name);
        let free = w.send_exempt(&absent).await;
        if !free.ok() || exempted(&absent) != 1 {
            failures.push(format!("{what} empty: {} lines, {}", exempted(&absent), free.brief()));
        }
        let got = w.send_exempt(&owned).await;
        if got.status != 404 || exempted(&owned) != 0 {
            failures.push(format!("{what} hidden: {} lines, {}", exempted(&owned), got.brief()));
        }
        untouched(&w.r, &what, &owned, &row, &mut failures);
    }
    report(failures);
}

/// A walk that reaches its check limit refuses a hidden object as it refuses an empty path.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_at_its_check_limit_answers_alike() {
    let wasm = have_probe();
    let mut failures = Vec::new();
    for c in capped_with(None, None) {
        for atomic in [false, true] {
            let w = world(&c, guarded(atomic), wasm.as_deref()).await;
            w.r.fault.force_probe_bound();
            for chan in EVERY_CHAN {
                if !chan.modes().contains(&atomic) || (chan.guest() && wasm.is_none()) || chan == Chan::Seal {
                    continue;
                }
                let (absent, owned, row) = w.pair(HIDING);
                let what = format!("[{} atomic={atomic}] {chan:?}", c.b.name);
                let free = w.send(chan, &absent, Wrong::default(), false).await;
                if free.status != 409 || !free.body.contains("ancestor-claim") {
                    failures.push(format!("{what} empty: {}", free.brief()));
                }
                let got = w.send(chan, &owned, Wrong::default(), false).await;
                differ(&what, "hidden", &free, &got, &mut failures);
                untouched(&w.r, &what, &owned, &row, &mut failures);
            }
        }
    }
    report(failures);
}

/// A walk that outlives the verb's wall ends a write of a hidden object as it ends one of an empty path,
/// and the verb does not get to handle it.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_past_the_deadline_answers_alike() {
    let mut failures = Vec::new();
    for c in capped_with(None, None) {
        for atomic in [false, true] {
            let w = world(&c, guarded(atomic), None).await;
            let mut slow = spec(&w.r.owner);
            slow.limits.wall_clock_ms = 500;
            w.r.exec.register_native_verb(&format!("{}/{{id}}:nat", w.base), slow.clone(), writer());
            w.r.exec.register_native_verb(&format!("{}/{{id}}:nat", w.home), slow, writer());
            w.r.fault.delay_probe(std::time::Duration::from_millis(900));
            for chan in [Chan::BoundSet, Chan::SetAt, Chan::SetSubject, Chan::SetSubjectAt] {
                let (absent, owned, row) = w.pair(HIDING);
                let what = format!("[{} atomic={atomic}] {chan:?}", c.b.name);
                let free = w.send(chan, &absent, Wrong::default(), true).await;
                if !free.body.contains("\"restact_code\":\"timeout\"") {
                    failures.push(format!("{what} empty: {}", free.brief()));
                }
                let got = w.send(chan, &owned, Wrong::default(), true).await;
                differ(&what, "hidden", &free, &got, &mut failures);
                untouched(&w.r, &what, &owned, &row, &mut failures);
            }
        }
    }
    report(failures);
}

impl World {
    /// A \`PUT\` carrying the operator exemption signal.
    async fn send_exempt(&self, path: &str) -> Answer {
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/act/{path}"))
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(axum::http::header::CONTENT_TYPE, JSON)
            .header("x-restact-operator-exempt", "ancestor-claim")
            .body(axum::body::Body::from(r#"{"k":"v"}"#))
            .expect("request");
        let resp = tower::ServiceExt::oneshot(crate::grants::test_router(&self.r.st), req).await.expect("response");
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Answer { status, headers: Vec::new(), body: String::from_utf8_lossy(&bytes).replace(path, "{p}") }
    }
}
