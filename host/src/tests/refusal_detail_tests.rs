//! ADR-0173 D10: no guest-visible detail built in the execution engine names a principal.
//!
//! Child of [`super`] (`delegation_stamp_tests`), reusing its world (`W`, `bk`, `finish`). A stranger
//! (`zed-<random>`, a name no fixture path contains) runs verbs of another owner and every refusal cause the
//! `object` capability and `compose` can meet is driven from Wasm, JavaScript and Python verbs, in process
//! (every backend) and under `RESTACT_ISOLATION=process`. The verb catches the refusal and returns its text, so
//! what the table checks is what a guest can read:
//!
//! - control: the refusal happened (the answer is an error carrying the cause's code), and, where the owner
//!   may do the same call, the owner's run succeeds, so a row that never refuses cannot pass;
//! - rule: the text never contains the caller's real subject.
//!
//! Script verbs have no `set-bytes` binding, so those two rows are Wasm only. The Wasm `compose` rows deploy
//! their parent with `calls=` only (`object=deny` would reach the child frame); the JavaScript and Python
//! parents hold `compose` alone. One filter selects the file: `cargo test -p restactd --lib rdt_`.

use super::*;

// ---- artifacts ---------------------------------------------------------------

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn wasm(name: &str, file: &str) -> Option<Vec<u8>> {
    let b = std::fs::read(root().join(format!("examples/{name}/target/wasm32-wasip1/release/{file}.wasm"))).ok();
    if b.is_none() {
        crate::tests::require_artifact::missing(
            crate::tests::require_artifact::Artifact::Demo,
            &format!("{file}.wasm"),
        );
    }
    b
}

/// Registers the Python runner on `w`; false (a loud skip, or a panic under `RESTACT_REQUIRE_PY=1`) when unbuilt.
fn with_py(w: &W) -> bool {
    let p = root().join("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    if !p.exists() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Py, "py_runner.wasm");
        return false;
    }
    crate::bootstrap::bootstrap_py_runner(&w.st, p.to_str().expect("utf8"));
    true
}

// ---- the verbs ---------------------------------------------------------------

/// `op|path|key|rest`: one call, its refusal returned as `ERR:<text>` (the text carries the code).
const JS: &str = r#"function invoke(i){ var a=i.split("|"), op=a[0], p=a[1], k=a[2];
  try {
    if (op==="set") obj.set(k,"v");
    else if (op==="set_at") obj.setAt(p,k,"v");
    else if (op==="set_at_if") obj.setAtIf(p,k,"v",undefined);
    else if (op==="remove") obj.remove(k);
    else if (op==="remove_at") obj.removeAt(p,k);
    else if (op==="compose") return compose(p, a.slice(3).join("|"));
    return "OK";
  } catch(e) { return "ERR:"+String(e && e.message); } }"#;

const PY: &str = "def invoke(i):\n\
    \x20   a = i.split('|')\n\
    \x20   op = a[0]\n\
    \x20   p = a[1]\n\
    \x20   k = a[2]\n\
    \x20   try:\n\
    \x20       if op == 'set': obj.set(k, 'v')\n\
    \x20       elif op == 'set_at': obj.set_at(p, k, 'v')\n\
    \x20       elif op == 'set_at_if': obj.set_at_if(p, k, 'v')\n\
    \x20       elif op == 'remove': obj.remove(k)\n\
    \x20       elif op == 'remove_at': obj.remove_at(p, k)\n\
    \x20       elif op == 'compose': return compose(p, '|'.join(a[3:]))\n\
    \x20       return 'OK'\n\
    \x20   except Exception as e:\n\
    \x20       return 'ERR:' + str(e)\n";

const CHILD_WRITE: &str = "x";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Set,
    SetAt,
    SetAtIf,
    Remove,
    RemoveAt,
    SetBytes,
    SetBytesAt,
    Compose,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Set => "set",
            Op::SetAt => "set_at",
            Op::SetAtIf => "set_at_if",
            Op::Remove => "remove",
            Op::RemoveAt => "remove_at",
            Op::SetBytes => "set_bytes",
            Op::SetBytesAt => "set_bytes_at",
            Op::Compose => "compose",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Tier {
    Js,
    Py,
    Wasm,
}

/// One refusal cause: the ops it applies to, the path the `_at` ops name, the property key, and whether the
/// owner may make the same call (the live-fixture control).
struct Cause {
    name: &'static str,
    ops: &'static [Op],
    owner_ok: bool,
}

const WRITES: &[Op] = &[Op::Set, Op::SetAt, Op::SetAtIf, Op::Remove, Op::RemoveAt, Op::SetBytes, Op::SetBytesAt];
const AT: &[Op] = &[Op::SetAt, Op::SetAtIf, Op::RemoveAt, Op::SetBytesAt];

const CAUSES: &[Cause] = &[
    // The object (bound, or another path) is the owner's and the stranger has no write grant.
    Cause { name: "no-grant", ops: WRITES, owner_ok: true },
    // A path every caller is refused (ADR-0109 D12).
    Cause { name: "reserved-path", ops: AT, owner_ok: false },
    // The object is open to write, the property's ACL admits only the owner.
    Cause { name: "property-acl", ops: &[Op::Set, Op::Remove, Op::SetAt, Op::SetAtIf, Op::RemoveAt], owner_ok: true },
    // Creating under a governed prefix whose anchor the stranger may not write (ADR-0085).
    Cause { name: "governed-prefix", ops: &[Op::SetAt, Op::SetAtIf, Op::SetBytesAt], owner_ok: true },
    // The compose edge's execute check against the stranger (the child admits only its owner).
    Cause { name: "execute", ops: &[Op::Compose], owner_ok: true },
    // A parent that holds only compose, whose child's write is refused.
    Cause { name: "child-write", ops: &[Op::Compose], owner_ok: true },
];

/// What a cell needs, built once per (world, cause).
struct Fx {
    at: String,
    zed: String,
    zt: String,
    /// The object the verbs are bound to.
    bound: String,
    /// The path the `_at` ops name.
    path: String,
    key: &'static str,
    /// For the compose causes: the child route.
    child: String,
}

async fn put_open(w: &W, tok: &str, name: &str, body: Value) {
    let r = w.req("PUT", &format!("/act/{name}"), Some(tok), Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup {name}: {}", r.text);
}

async fn deploy_script(w: &W, tok: &str, route: &str, lang: &str, exec: &str, extra: &str, src: &str) {
    let r = w
        .raw(
            "POST",
            &format!("/act/modules?verb={route}&kind=action&exec={exec}&lang={lang}&wall_ms=30000&{extra}"),
            tok,
            lang,
            src.as_bytes().to_vec(),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {route} ({lang}, {extra}): {}", r.text);
}

async fn deploy_wasm(w: &W, tok: &str, route: &str, extra: &str, bytes: &[u8]) {
    let r = w
        .raw(
            "POST",
            &format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms=30000&{extra}"),
            tok,
            "application/wasm",
            bytes.to_vec(),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy wasm {route} ({extra}): {}", r.text);
}

struct Mods {
    /// obj-remove-probe: set, set-at, set-at-if, remove, remove-at, compose.
    rm: Option<Vec<u8>>,
    /// obj-probe: set-bytes, set-bytes-at.
    bytes: Option<Vec<u8>>,
    py: bool,
}

/// An object the stranger may read, so a refused call answers `forbidden` and not as an empty path.
async fn readable(w: &W, tok: &str, name: &str) {
    put_open(w, tok, name, json!({"seed": "1", "$policy": {"read": ["public"]}})).await;
}

/// The object, the verbs of every tier on it, and the cause's own arrangement.
async fn setup(w: &W, c: &Cause, m: &Mods) -> Fx {
    let alice = uniq("alice");
    let zed = uniq("zed");
    let (at, zt) = (token(&alice), token(&zed));
    let bound = uniq("rdobj");
    let key = if c.name == "property-acl" { "locked" } else { "k" };
    let mut fx = Fx { at, zed, zt, bound: bound.clone(), path: String::new(), key, child: String::new() };
    let obj_extra = "object=allow";

    match c.name {
        "no-grant" => {
            readable(w, &fx.at, &bound).await;
            fx.path = uniq("rdfor");
            readable(w, &fx.at, &fx.path).await;
        }
        "reserved-path" => {
            readable(w, &fx.at, &bound).await;
            fx.path = "tokens/grants/rdzz".to_string();
        }
        "property-acl" => {
            put_open(
                w,
                &fx.at,
                &bound,
                json!({"seed": "1", "$policy": {"read": ["public"], "write": ["public"], "delete": ["owner"]}}),
            )
            .await;
            fx.path = bound.clone();
        }
        "governed-prefix" => {
            let anchor = uniq("rdgov");
            put_open(w, &fx.at, &anchor, json!({"seed": "1", "$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"], "inherit": true}})).await;
            readable(w, &fx.at, &bound).await;
            fx.path = anchor;
        }
        "execute" | "child-write" => {
            readable(w, &fx.at, &bound).await;
            // The child lives on its own object so its route is its own.
            let co = uniq("rdchild");
            readable(w, &fx.at, &co).await;
            fx.child = format!("{co}:c");
            if c.name == "execute" {
                deploy_script(
                    w,
                    &fx.at,
                    &fx.child,
                    "text/javascript",
                    "owner",
                    "",
                    "function invoke(i){ return \"OK\"; }",
                )
                .await;
            } else {
                // Not the catching verb: the child's refusal must surface as the parent's compose error.
                deploy_script(
                    w,
                    &fx.at,
                    &fx.child,
                    "text/javascript",
                    "public",
                    obj_extra,
                    "function invoke(i){ obj.set(\"k_child\",\"v\"); return \"OK\"; }",
                )
                .await;
            }
        }
        other => panic!("unknown cause {other}"),
    }

    let calls = if fx.child.is_empty() { String::new() } else { format!("calls={}", fx.child) };
    // A compose-only script parent holds no `object` grant; every other verb does.
    let parent_extra =
        if c.name == "child-write" || c.name == "execute" { calls.clone() } else { obj_extra.to_string() };
    deploy_script(w, &fx.at, &format!("{bound}:js"), "text/javascript", "public", &parent_extra, JS).await;
    if m.py {
        deploy_script(w, &fx.at, &format!("{bound}:py"), "text/x-python", "public", &parent_extra, PY).await;
    }
    if let Some(b) = &m.rm {
        // The Wasm parent of the compose causes holds `compose` alone.
        let grants = if calls.is_empty() { obj_extra.to_string() } else { calls.clone() };
        deploy_wasm(w, &fx.at, &format!("{bound}:wr"), &grants, b).await;
    }
    if let Some(b) = &m.bytes {
        deploy_wasm(w, &fx.at, &format!("{bound}:wb"), obj_extra, b).await;
    }
    if c.name == "property-acl" {
        // One declaration per object: every verb on it resolves the same property.
        let r = w
            .req(
                "PUT",
                &format!("/act/{bound}:js/props"),
                Some(&fx.at),
                Some(json!({"dataProperties": [{"name": "locked", "acl": {"read": ["public"], "write": ["owner"]}}]})),
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "declare props: {}", r.text);
    }
    fx
}

/// The route and body of one cell, or None when the tier cannot make the call.
fn cell(fx: &Fx, c: &Cause, tier: Tier, op: Op) -> Option<(String, String)> {
    // A key per op and tier, so the owner control of one never changes what the next one compares against.
    let kk = format!("k_{}_{tier:?}", op.name());
    // Each governed cell creates its own path: the owner control creates it, so a shared one reaches the gate once.
    let gp = format!("{}/c_{}_{tier:?}", fx.path, op.name());
    let p = if c.name == "governed-prefix" { gp.as_str() } else { fx.path.as_str() };
    let (p, k) = (p, if fx.key == "locked" { "locked" } else { kk.as_str() });
    let inner = if c.name == "execute" { "x".to_string() } else { CHILD_WRITE.to_string() };
    match tier {
        Tier::Js | Tier::Py => {
            let v = if tier == Tier::Js { "js" } else { "py" };
            let body = match op {
                Op::SetBytes | Op::SetBytesAt => return None,
                Op::Compose => format!("compose|{}|-|{inner}", fx.child),
                _ => format!("{}|{p}|{k}", op.name()),
            };
            Some((format!("{}:{v}", fx.bound), body))
        }
        Tier::Wasm => match op {
            Op::SetBytes => Some((format!("{}:wb", fx.bound), "multi\nsetbytes - hello".to_string())),
            Op::SetBytesAt => Some((format!("{}:wb", fx.bound), format!("multi\nsetbytesat {p} - hello"))),
            Op::Set => Some((format!("{}:wr", fx.bound), format!("set {k} v"))),
            Op::Remove => Some((format!("{}:wr", fx.bound), format!("rm {k}"))),
            Op::SetAt => Some((format!("{}:wr", fx.bound), format!("setat {p} {k} v"))),
            Op::SetAtIf => Some((format!("{}:wr", fx.bound), format!("setatif {p} {k} v -"))),
            Op::RemoveAt => Some((format!("{}:wr", fx.bound), format!("rmat {p} {k}"))),
            Op::Compose => Some((format!("{}:wr", fx.bound), format!("call {} {inner}", fx.child))),
        },
    }
}

async fn run_table(w: &W, n: &str, m: &Mods, governed: bool) {
    let mut leaks: Vec<String> = Vec::new();
    let mut cells = 0usize;
    for c in CAUSES {
        // The governed-prefix cause needs `RESTACT_POLICY_INHERITANCE`, which only an in-process world sets.
        if (c.name == "governed-prefix") != governed {
            continue;
        }
        let fx = setup(w, c, m).await;
        let tiers = [Some(Tier::Js), m.py.then_some(Tier::Py), m.rm.is_some().then_some(Tier::Wasm)];
        for tier in tiers.into_iter().flatten() {
            for &op in c.ops {
                let Some((route, body)) = cell(&fx, c, tier, op) else { continue };
                // Wasm set-bytes is the obj-probe module, which only some worlds carry.
                if tier == Tier::Wasm && matches!(op, Op::SetBytes | Op::SetBytesAt) && m.bytes.is_none() {
                    continue;
                }
                let at = format!("[{n}/{}/{tier:?}/{}]", c.name, op.name());
                cells += 1;
                let r = w.raw("POST", &format!("/act/{route}"), &fx.zt, "text/plain", body.clone().into_bytes()).await;
                if c.name == "property-acl" {
                    // A declared-`acl` refusal ends the call though the verb catches it, so the answer is the
                    // host's problem body.
                    assert_eq!(r.status, StatusCode::FORBIDDEN, "{at} the refusal ends the call: {}", r.text);
                    assert!(r.text.contains(r#""restact_code":"forbidden""#), "{at} wrong code: {:?}", r.text);
                } else {
                    assert_eq!(r.status, StatusCode::OK, "{at} the verb caught the refusal and answered: {}", r.text);
                    // Control: the call was refused, with the cause's code.
                    assert!(r.text.contains("ERR:"), "{at} the stranger's call must be refused, got {:?}", r.text);
                    // The exact code token: `ERR:forbidden:` from a Wasm verb, `\u{1}forbidden\u{1}` from a script.
                    assert!(
                        r.text.contains("ERR:forbidden:") || r.text.contains("\u{1}forbidden\u{1}"),
                        "{at} refused with the wrong code: {:?}",
                        r.text
                    );
                }
                if c.owner_ok {
                    let ok =
                        w.raw("POST", &format!("/act/{route}"), &fx.at, "text/plain", body.clone().into_bytes()).await;
                    // Not forbidden: a compare-and-set against a key an earlier owner call wrote may still mismatch.
                    assert!(
                        ok.status == StatusCode::OK && !ok.text.contains("forbidden"),
                        "{at} control: the owner's same call is not refused: {} {:?}",
                        ok.status,
                        ok.text
                    );
                }
                // Rule: nothing the guest reads names the caller.
                if r.text.contains(&fx.zed) {
                    leaks.push(format!("{at} {}", r.text.replace('\n', " ")));
                }
            }
        }
    }
    assert!(cells > 0, "[{n}] the table ran no cells");
    assert!(
        leaks.is_empty(),
        "[{n}] {} of {cells} cells let the caller's real subject reach the guest:\n  {}",
        leaks.len(),
        leaks.join("\n  ")
    );
}

fn mods(w: &W) -> Option<Mods> {
    let m = Mods {
        rm: wasm("obj-remove-probe", "obj_remove_probe"),
        bytes: wasm("obj-probe", "obj_probe"),
        py: with_py(w),
    };
    (m.rm.is_some() && m.bytes.is_some()).then_some(m)
}

/// An in-process world with policy inheritance on (the process worker reads it from its environment).
fn governed_world(store: Arc<dyn Store>) -> Option<W> {
    if !have_runner() {
        return None;
    }
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_policy_inheritance(true);
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    // The data plane accepts a folder marker only where its own state has folder rules on.
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.policy_inheritance = true;
    Some(W::from(finish(Arc::new(st), &store), store, None))
}

#[tokio::test(flavor = "multi_thread")]
async fn rdt_refusal_details_never_name_the_caller_in_process() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else { return };
        let Some(m) = mods(&w) else { return };
        run_table(&w, b.name, &m, false).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rdt_governed_prefix_refusal_never_names_the_caller() {
    for b in bk() {
        let Some(w) = governed_world(b.store.clone()) else { return };
        let Some(m) = mods(&w) else { return };
        run_table(&w, b.name, &m, true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rdt_refusal_details_never_name_the_caller_under_process_isolation() {
    let Some(w) = W::process_isolated() else { return };
    let Some(m) = mods(&w) else { return };
    run_table(&w, "process", &m, false).await;
}
