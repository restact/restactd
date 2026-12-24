//! A write refused after its creation was admitted leaves nothing that lets a later write of the same object
//! go uncounted against the owner's object limit (ADR-0129).
//!
//! Every store: cargo test -p restactd --lib creation_admission_cache
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request};

use crate::ancestry_guard::AncestryGuard;
use crate::store::Attrs;
use crate::tests::grants_tests::token;
use crate::tests::hidden_size_cap_tests::{capped_with, Capped};
use crate::tests::path_depth_tests::{have_probe, name, report, rig_with, scratch, spec, Rig, Verb};
use crate::wasm_exec::{NativeCtx, NativeHandler};

/// Over the storage limit of `STORAGE` bytes.
const OVER_STORAGE: &str = "0123456789";
const STORAGE: u64 = 4;

/// A value over the object size limit.
fn huge() -> String {
    "v".repeat(1_100_000)
}

struct World {
    r: Rig,
    token: String,
    /// The object under test, the one staged between, and the route that writes the others.
    p: String,
    q: String,
    other: String,
    _scratch: [crate::tests::grants_tests::Scratch; 3],
}

async fn world(c: &Capped, atomic: bool, guard: bool, wasm: &[u8]) -> World {
    let (root, home, who) = (name("ac"), name("hm"), name("bob"));
    let r = rig_with(c.store.clone(), atomic, None, None, |exec| {
        if guard {
            exec.set_ancestry_guard(AncestryGuard::Objects);
        }
    });
    Verb::Guest(wasm).deploy_as(&r, &format!("{root}/{{id}}"), "run", spec(&r.owner)).await;
    Verb::Guest(wasm).deploy_as(&r, &format!("{home}/{{id}}"), "run", spec(&r.owner)).await;
    let _scratch = [scratch(&c.b, &root), scratch(&c.b, &home), scratch(&c.b, &who)];
    World {
        token: token(&who),
        p: format!("{root}/p"),
        q: format!("{root}/q"),
        other: format!("{home}/x"),
        r,
        _scratch,
    }
}

impl World {
    /// Runs `lines` in one frame of the verb bound to `at`, answering the status and the answer's lines.
    async fn run(&self, at: &str, lines: &[String]) -> (u16, Vec<String>) {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/{at}:run"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(format!("multi\n{}", lines.join("\n"))))
            .expect("request");
        let resp = tower::ServiceExt::oneshot(crate::grants::test_router(&self.r.st), req).await.expect("response");
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        (status, String::from_utf8_lossy(&bytes).lines().map(str::to_string).collect())
    }
}

/// Each line's `ok` or refusal code.
fn codes(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|l| match l.strip_prefix("ERR:") {
            Some(rest) => rest.split(':').next().unwrap_or_default().to_string(),
            None => "ok".to_string(),
        })
        .collect()
}

/// How the first write of P is refused after its admission.
#[derive(Clone, Copy, Debug, PartialEq)]
enum First {
    Size,
    Storage,
    BlobWrite,
}

/// Which write of P is made: the property write or the binary one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Write {
    Value,
    Bytes,
}

impl Write {
    fn line(self, w: &World, bound: bool, content: &str) -> String {
        match (self, bound) {
            (Write::Value, true) => format!("set a {content}"),
            (Write::Value, false) => format!("setat {} a {content}", w.p),
            (Write::Bytes, true) => format!("setbytes text/plain {content}"),
            (Write::Bytes, false) => format!("setbytesat {} text/plain {content}", w.p),
        }
    }
}

/// (the first write of P, how it is refused, the retry)
const CASES: [(Write, First, Write); 6] = [
    (Write::Value, First::Size, Write::Value),
    (Write::Value, First::Size, Write::Bytes),
    (Write::Bytes, First::Storage, Write::Bytes),
    (Write::Bytes, First::Storage, Write::Value),
    (Write::Bytes, First::BlobWrite, Write::Bytes),
    (Write::Bytes, First::BlobWrite, Write::Value),
];

/// With room for one object: a write of P refused after its admission, Q staged, then a write of P. The last is
/// refused `quota` at its call, and Q is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_retried_after_a_later_refusal_is_counted_again() {
    let Some(wasm) = have_probe() else { return };
    let mut failures = Vec::new();
    // P bound, in both modes; P another object, held only under atomic invocation.
    let places = [(true, false), (true, true), (false, true)];
    for c in capped_with(Some(1), Some(STORAGE)) {
        for (bound, atomic) in places {
            for (first, how, retry) in CASES {
                let w = world(&c, atomic, false, &wasm).await;
                let content = match how {
                    First::Size => huge(),
                    First::Storage => OVER_STORAGE.to_string(),
                    First::BlobWrite => "bad".to_string(),
                };
                if how == First::BlobWrite {
                    w.r.fault.fail_put_data_blob(&crate::store::sha256_hex(b"bad"));
                }
                let at = if bound { &w.p } else { &w.other };
                let lines = [first.line(&w, bound, &content), format!("setat {} a 1", w.q), retry.line(&w, bound, "x")];
                let what = format!(
                    "[{} atomic={atomic} bound={bound}] {first:?} refused by {how:?}, then {retry:?}",
                    c.b.name
                );
                let want_first = match how {
                    First::Size => "object-too-large",
                    First::Storage => "quota",
                    First::BlobWrite => "unavailable",
                };
                let (status, got) = w.run(at, &lines).await;
                if status != 200 || codes(&got) != [want_first, "ok", "quota"] {
                    failures.push(format!(
                        "{what}: {status} {:?}",
                        got.iter().map(|l| &l[..l.len().min(120)]).collect::<Vec<_>>()
                    ));
                }
                if w.r.stored(&w.q).is_empty() || !w.r.stored(&w.p).is_empty() {
                    failures.push(format!(
                        "{what}: Q stored {}, P stored {}",
                        !w.r.stored(&w.q).is_empty(),
                        !w.r.stored(&w.p).is_empty()
                    ));
                }
            }
        }
    }
    report(failures);
}

/// Controls: a retry with nothing between is admitted, and a creation the frame still leaves set is not
/// counted against itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_with_room_is_admitted() {
    let Some(wasm) = have_probe() else { return };
    let mut failures = Vec::new();
    let places = [(true, false), (true, true), (false, true)];
    for c in capped_with(Some(1), Some(STORAGE)) {
        for (bound, atomic) in places {
            let at_of = |w: &World| if bound { w.p.clone() } else { w.other.clone() };
            for (first, how) in [(Write::Value, First::Size), (Write::Bytes, First::Storage)] {
                let w = world(&c, atomic, false, &wasm).await;
                let content = if how == First::Size { huge() } else { OVER_STORAGE.to_string() };
                let lines = [first.line(&w, bound, &content), first.line(&w, bound, "x")];
                let want = if how == First::Size { "object-too-large" } else { "quota" };
                let (status, got) = w.run(&at_of(&w), &lines).await;
                if status != 200 || codes(&got) != [want, "ok"] || w.r.stored(&w.p).is_empty() {
                    failures.push(format!(
                        "[{} atomic={atomic} bound={bound}] {how:?}: {status} {:?}",
                        c.b.name,
                        codes(&got)
                    ));
                }
            }
            // P left set fills the limit by itself; a second name on it is still admitted.
            let w = world(&c, atomic, false, &wasm).await;
            let second = if bound { "set b 1".to_string() } else { format!("setat {} b 1", w.p) };
            let lines = [Write::Value.line(&w, bound, "x"), second];
            let (status, got) = w.run(&at_of(&w), &lines).await;
            if status != 200 || codes(&got) != ["ok", "ok"] {
                failures.push(format!(
                    "[{} atomic={atomic} bound={bound}] second name: {status} {:?}",
                    c.b.name,
                    codes(&got)
                ));
            }
        }
    }
    report(failures);
}

/// Sets `a` on P, removes it, creates Q and sets `a` on P again, reporting each.
fn remover() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let input: serde_json::Value = serde_json::from_slice(ctx.input()).expect("input");
        let (p, q) = (input["p"].as_str().expect("p"), input["q"].as_str().expect("q"));
        let one = serde_json::json!(1);
        let bound = input["bound"] == true;
        let done = [
            if bound { ctx.set_value("a", &one) } else { ctx.set_value_at(p, "a", &one) },
            if bound { ctx.remove("a") } else { ctx.remove_at(p, "a") },
            ctx.set_value_at(q, "a", &one),
            if bound { ctx.set_value("a", &one) } else { ctx.set_value_at(p, "a", &one) },
        ];
        let out: Vec<String> = done.into_iter().map(|r| r.map_or_else(|e| e.code, |()| "ok".to_string())).collect();
        Ok(out.join(",").into_bytes())
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_retried_after_a_removal_is_counted_again() {
    let Some(wasm) = have_probe() else { return };
    let mut failures = Vec::new();
    for c in capped_with(Some(1), Some(STORAGE)) {
        for (bound, atomic) in [(true, false), (true, true), (false, true)] {
            let w = world(&c, atomic, false, &wasm).await;
            let at = if bound { &w.p } else { &w.other };
            let route = at.rsplit_once('/').expect("a parent").0;
            w.r.exec.register_native_verb(&format!("{route}/{{id}}:rm"), spec(&w.r.owner), remover());
            let body = serde_json::json!({ "p": w.p, "q": w.q, "bound": bound }).to_string();
            let req = Request::builder()
                .method("POST")
                .uri(format!("/act/{at}:rm"))
                .header(header::AUTHORIZATION, format!("Bearer {}", w.token))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request");
            let resp = tower::ServiceExt::oneshot(crate::grants::test_router(&w.r.st), req).await.expect("response");
            let status = resp.status().as_u16();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            let got = String::from_utf8_lossy(&bytes).to_string();
            if status != 200 || got != "ok,ok,ok,quota" {
                failures.push(format!("[{} atomic={atomic} bound={bound}]: {status} {got}", c.b.name));
            }
        }
    }
    report(failures);
}

/// A guard refusal stays the frame's answer for that object, with the same code and detail.
#[tokio::test(flavor = "multi_thread")]
async fn a_guard_refusal_is_the_frames_answer_again() {
    let Some(wasm) = have_probe() else { return };
    let mut failures = Vec::new();
    for c in capped_with(Some(100), None) {
        for (bound, atomic) in [(true, false), (true, true), (false, true)] {
            for write in [Write::Value, Write::Bytes] {
                let w = world(&c, atomic, true, &wasm).await;
                let below = Attrs::from([("$owner".to_string(), serde_json::Value::from(w.r.owner.clone()))]);
                w.r.st.store.put_attrs(&format!("{}/below", w.p), &below).expect("seed below");
                let at = if bound { &w.p } else { &w.other };
                let lines = [write.line(&w, bound, "x"), write.line(&w, bound, "x")];
                let (status, got) = w.run(at, &lines).await;
                if status != 200 || codes(&got) != ["ancestor-claim", "ancestor-claim"] || got[0] != got[1] {
                    failures.push(format!("[{} atomic={atomic} bound={bound}] {write:?}: {status} {got:?}", c.b.name));
                }
                if !w.r.stored(&w.p).is_empty() {
                    failures.push(format!("[{} atomic={atomic} bound={bound}] {write:?}: P stored", c.b.name));
                }
            }
        }
    }
    report(failures);
}
