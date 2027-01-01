//! The invocation tree's in-flight bytes (restactd#183, ADR-0152 D3).
//!
//! Every buffered write counts against its row owner's cap at the call: net staged bytes plus the
//! superseded ones, with each object's committed charge credited once per tree. Cap 100 throughout;
//! each scenario opens a fresh capped store so held bytes never leak between them.
use super::*;
use crate::store::AttrsExt as _;
use crate::tests::storage_quota_tests::{backends as capped, Be};

fn held(fx: &Fx, who: &str) -> u64 {
    fx.st.store.owner_stored_bytes(who).unwrap()
}

/// The invocation's lines; one that dies (a commit-time refusal) is `INVOCATION:` lines so the
/// assertion names what the guest saw instead of panicking.
fn go(fx: &Fx, who: &str, verb: &str, path: &str, ops: &str) -> Vec<String> {
    fx.try_run(who, verb, path, ops).unwrap_or_else(|e| {
        vec![format!("INVOCATION:{e:?}"), "INVOCATION".into(), "INVOCATION".into(), "INVOCATION".into()]
    })
}

fn fill(c: char, n: usize) -> String {
    c.to_string().repeat(n)
}

/// A refused write never reaches `put_blob`: the puts since `before` are exactly the admitted writes.
#[track_caller]
fn assert_only_admitted_put(fx: &Fx, before: usize, out: &[String], n: &str) {
    let ok = out.iter().filter(|l| *l == "ok").count();
    assert_eq!(fx.store.blob_puts() - before, ok, "[{n}] a refused write must not reach put_blob: {out:?}");
}

/// The fixture with subjects unique to this scenario, and the OPEN policy naming its `bob`.
struct T {
    fx: Fx,
    a: String,
    b: String,
    open: String,
}

impl std::ops::Deref for T {
    type Target = Fx;
    fn deref(&self) -> &Fx {
        &self.fx
    }
}

async fn fx_on(wasm: &[u8], b: &Be, atomic: bool) -> T {
    let tag: String = uniq("if").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
    let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
    let (a, bob) = (leak(format!("al{tag}")), leak(format!("bo{tag}")));
    let fx = Fx::new(wasm, b.store.clone(), Opts { atomic, subjects: Some((a, bob)), ..Opts::default() }).await;
    let open = format!(r#"{{"read":["public"],"write":["owner","sub:{bob}"],"delete":["owner"]}}"#);
    T { fx, a: a.into(), b: bob.into(), open }
}

/// A fixture plus an alice-owned object whose verb `caller` may compose `home:run` (parent and child
/// both bound to `home`).
async fn compose_fx(wasm: &[u8], b: &Be, atomic: bool, tag: &str) -> (T, String) {
    let fx = fx_on(wasm, b, atomic).await;
    let home = fx.p(tag);
    fx.seed(&home, json!({"a":"1"}), &fx.open).await;
    fx.deploy(wasm, "caller", "action", &format!("&object=allow&calls={home}:run")).await;
    (fx, home)
}

/// H6: two bound `set-bytes` in one invocation are one tree's 60 + 60, so the second is refused at
/// the call. The same two across invocations, and an overwrite netting +30, are admitted.
#[tokio::test]
async fn h6_bound_set_bytes_count_what_the_invocation_already_staged() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fx_on(&wasm, &b, atomic).await;
            let home = fx.p("h6");
            fx.seed(&home, json!({"a":"1"}), &fx.open).await;
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.b,
                "run",
                &home,
                &format!("setbytes text/plain {}\nsetbytes text/plain {}", fill('a', 60), fill('b', 60)),
            );
            assert_eq!(out[0], "ok", "[{n}] {out:?}");
            assert_eq!(code(&out[1]), "quota", "[{n}] 60 staged + 60 more is 120 > 100, refused at the call: {out:?}");
            assert_only_admitted_put(&fx, puts, &out, &n);
            assert_eq!(held(&fx, &fx.a), 60, "[{n}] the refused write added nothing; the first 60 committed");

            let out = go(&fx, &fx.b, "run", &home, &format!("setbytes text/plain {}", fill('c', 60)));
            assert_eq!(out, ["ok"], "[{n}] a separate invocation overwrites the 60: {out:?}");
            let out = go(&fx, &fx.b, "run", &home, &format!("setbytes text/plain {}", fill('d', 90)));
            assert_eq!(out, ["ok"], "[{n}] 60 -> 90 in one call is net +30: {out:?}");
            assert_eq!(held(&fx, &fx.a), 90, "[{n}]");
        }
    }
}

/// H7: the same three legs through `set-bytes-at` on a foreign object `x`. Under `atomic-invocation`
/// it is buffered, so 60 + 60 in one invocation is refused at the call; without it each call commits
/// and replaces (net 0), so the rewrite is admitted and only a second object trips the store's tally.
/// The overwrite leg guards the base credit of a buffered foreign write.
#[tokio::test]
async fn h7_set_bytes_at_counts_what_the_invocation_already_staged() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fx_on(&wasm, &b, atomic).await;
            let (home, x) = (fx.p("h7-home"), fx.p("h7-x"));
            for p in [&home, &x] {
                fx.seed(p, json!({"a":"1"}), &fx.open).await;
            }
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.b,
                "run",
                &home,
                &format!("setbytesat {x} text/plain {}\nsetbytesat {x} text/plain {}", fill('a', 60), fill('b', 60)),
            );
            if atomic {
                assert_eq!(out[0], "ok", "[{n}] {out:?}");
                assert_eq!(code(&out[1]), "quota", "[{n}] 60 staged + 60 more on x: {out:?}");
                assert_only_admitted_put(&fx, puts, &out, &n);
            } else {
                assert_eq!(out, ["ok", "ok"], "[{n}] a committing rewrite of x is net 0: {out:?}");
            }
            let out = go(&fx, &fx.b, "run", &home, &format!("setbytesat {x} text/plain {}", fill('c', 60)));
            assert_eq!(out, ["ok"], "[{n}] a separate invocation overwrites the 60: {out:?}");
            let out = go(&fx, &fx.b, "run", &home, &format!("setbytesat {x} text/plain {}", fill('d', 90)));
            assert_eq!(out, ["ok"], "[{n}] 60 -> 90 on x in one call is net +30: {out:?}");
            assert_eq!(held(&fx, &fx.a), 90, "[{n}]");
        }
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fx_on(&wasm, &b, atomic).await;
            let (home, x, y) = (fx.p("h7b-home"), fx.p("h7b-x"), fx.p("h7b-y"));
            for p in [&home, &x, &y] {
                fx.seed(p, json!({"a":"1"}), &fx.open).await;
            }
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.b,
                "run",
                &home,
                &format!("setbytesat {x} text/plain {}\nsetbytesat {y} text/plain {}", fill('a', 60), fill('b', 60)),
            );
            assert_eq!(out[0], "ok", "[{n}] {out:?}");
            assert_eq!(code(&out[1]), "quota", "[{n}] two objects of one owner, 60 + 60: {out:?}");
            assert_only_admitted_put(&fx, puts, &out, &n);
            assert!(fx.blob_ref(&y).is_none(), "[{n}] the refused write left y untouched");
        }
    }
}

/// H8: a conditional-mode (non-atomic) `set-bytes-at` commits at the call but still counts what the
/// tree has staged on the bound object for the same owner.
#[tokio::test]
async fn h8_a_committing_set_bytes_at_counts_the_bound_objects_staged_bytes() {
    let Some(wasm) = have_probe() else { return };
    for b in capped(100) {
        let n = b.name;
        let fx = fx_on(&wasm, &b, false).await;
        let (home, x) = (fx.p("h8-home"), fx.p("h8-x"));
        fx.seed(&home, json!({"a":"1"}), &fx.open).await;
        fx.seed(&x, json!({"a":"1"}), &fx.open).await;
        let puts = fx.store.blob_puts();
        let out = go(
            &fx,
            &fx.b,
            "run",
            &home,
            &format!("setbytes text/plain {}\nsetbytesat {x} text/plain {}", fill('a', 60), fill('b', 50)),
        );
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "quota", "[{n}] 60 staged + 50 is 110 > 100: {out:?}");
        assert_only_admitted_put(&fx, puts, &out, n);
        assert!(fx.blob_ref(&x).is_none(), "[{n}] nothing reached x");
    }
    for b in capped(100) {
        let fx = fx_on(&wasm, &b, false).await;
        let (home, x) = (fx.p("h8c-home"), fx.p("h8c-x"));
        fx.seed(&home, json!({"a":"1"}), &fx.open).await;
        fx.seed(&x, json!({"a":"1"}), &fx.open).await;
        let out = go(
            &fx,
            &fx.b,
            "run",
            &home,
            &format!("setbytes text/plain {}\nsetbytesat {x} text/plain {}", fill('a', 60), fill('b', 40)),
        );
        assert_eq!(out, ["ok", "ok"], "[{}] control: 60 + 40 is exactly the cap", b.name);
        assert_eq!(held(&fx, &fx.a), 100, "[{}]", b.name);
    }
}

/// H9: another writer fills the owner between the call (which passed) and the commit. The store
/// refuses at the commit, the invocation's writes are discarded and it answers `quota`; nothing of
/// the lost tree is counted afterwards.
#[tokio::test]
async fn h9_a_commit_time_loss_discards_the_invocation_and_answers_quota() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fx_on(&wasm, &b, atomic).await;
            let (home, filler) = (fx.p("h9-home"), fx.p("h9-filler"));
            fx.seed(&home, json!({"a":"1"}), &fx.open).await;
            let (inner, owner) = (fx.st.store.clone(), fx.a.clone());
            let bytes = vec![b'z'; 70];
            let sha = sha256(&bytes);
            let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let f2 = fired.clone();
            fx.store.before_next_row_write(move || {
                let pin = crate::store::BlobPin::new_tree();
                inner.put_data_blob(&sha, &bytes, &pin).expect("filler blob");
                let mut a = crate::store::Attrs::new();
                a.insert("$owner".into(), owner.into());
                a.insert("$blob".into(), sha.clone().into());
                a.insert("$blob-type".into(), "text/plain".into());
                a.insert("$blob-size".into(), "70".into());
                inner.put_attrs(&filler, &a).expect("filler row");
                f2.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let r = fx.try_run(&fx.b, "run", &home, &format!("setbytes text/plain {}", fill('a', 60)));
            assert!(
                fired.load(std::sync::atomic::Ordering::SeqCst),
                "[{n}] the injected writer ran, so the case is not vacuous"
            );
            assert!(matches!(r, Err(InvokeError::Quota(_))), "[{n}] a commit-time loss answers quota: {r:?}");
            assert!(fx.blob_ref(&home).is_none(), "[{n}] the invocation's write was discarded");
            assert_eq!(held(&fx, &fx.a), 70, "[{n}] only the other writer's bytes are held");
            // The lost tree's ledger died with it: 70 held + 30 is exactly the cap.
            let out = go(&fx, &fx.b, "run", &home, &format!("setbytes text/plain {}", fill('b', 30)));
            assert_eq!(out, ["ok"], "[{n}] nothing of the lost tree is still counted: {out:?}");
        }
    }
}

/// H10: a parent and a child over one object that holds a committed 80. Each staging nets against
/// that 80 once (base credited once per tree). A child staging 90 over the parent's staged 15 is 90
/// net + 15 superseded = 105 against the cap and is refused; a double credit would admit it. After
/// the child commits, the tree's ledger settles: the rest of the budget is exactly what is left.
#[tokio::test]
async fn h10_composition_credits_a_shared_objects_committed_bytes_once() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let (fx, home) = compose_fx(&wasm, &b, atomic, "h10a").await;
            assert_eq!(
                go(&fx, &fx.a, "run", &home, &format!("setbytes text/plain {}", fill('s', 80))),
                ["ok"],
                "[{n}] setup: 80 committed"
            );
            let out = go(
                &fx,
                &fx.a,
                "caller",
                &home,
                &format!(
                    "setbytes text/plain {}\ncall {home}:run setbytes text/plain {}",
                    fill('a', 15),
                    fill('b', 15)
                ),
            );
            assert_eq!(out, ["ok", "ok"], "[{n}] both 15s are admitted (the 80 is credited once): {out:?}");
        }
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let (fx, home) = compose_fx(&wasm, &b, atomic, "h10b").await;
            assert_eq!(
                go(&fx, &fx.a, "run", &home, &format!("setbytes text/plain {}", fill('s', 80))),
                ["ok"],
                "[{n}] setup: 80 committed"
            );
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.a,
                "caller",
                &home,
                &format!(
                    "setbytes text/plain {}\ncall {home}:run setbytes text/plain {}",
                    fill('a', 15),
                    fill('b', 90)
                ),
            );
            assert_eq!(out[0], "ok", "[{n}] {out:?}");
            assert_eq!(code(&out[1]), "quota", "[{n}] the child's 90 over the parent's staged 15 is refused: {out:?}");
            assert_only_admitted_put(&fx, puts, &out, &n);
        }
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let (fx, home) = compose_fx(&wasm, &b, atomic, "h10c").await;
            let (x, x2) = (fx.p("h10c-x"), fx.p("h10c-x2"));
            for p in [&x, &x2] {
                fx.seed(p, json!({"a":"1"}), &fx.open).await;
            }
            assert_eq!(
                go(&fx, &fx.a, "run", &home, &format!("setbytes text/plain {}", fill('s', 80))),
                ["ok"],
                "[{n}] setup: 80 committed"
            );
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.a,
                "caller",
                &home,
                &format!("call {home}:run setbytes text/plain {}\nsetbytesat {x} text/plain {}\nsetbytesat {x2} text/plain {}", fill('a', 15), fill('b', 85), fill('c', 1)),
            );
            assert_eq!(
                &out[..2],
                ["ok", "ok"],
                "[{n}] the child's 15 replaced the 80, then 85 more fills the cap exactly: {out:?}"
            );
            assert_eq!(code(&out[2]), "quota", "[{n}] one byte over: {out:?}");
            assert_only_admitted_put(&fx, puts, &out, &n);
        }
    }
}

/// H11: a frame that stages 60 and then traps leaves the 60 counted for the rest of the tree (its
/// bytes stay pinned until the tree ends), so a later 50 is refused.
/// Needs the obj-probe op `call-catch <route> <payload>`: a callee's error becomes an `ERR:` line
/// instead of ending the parent, which `call` does for a `probe-trap`.
#[tokio::test]
async fn h11_a_trapped_frames_staged_bytes_stay_counted_for_the_tree() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let (fx, home) = compose_fx(&wasm, &b, atomic, "h11").await;
            let x = fx.p("h11-x");
            fx.seed(&x, json!({"a":"1"}), &fx.open).await;
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.a,
                "caller",
                &home,
                &format!(
                    "call-catch {home}:run setbytes-trap text/plain {}\nsetbytesat {x} text/plain {}",
                    fill('a', 60),
                    fill('b', 50)
                ),
            );
            assert_eq!(
                code(&out[0]),
                "probe-trap",
                "[{n}] the child staged and trapped (without this the case is vacuous): {out:?}"
            );
            assert_eq!(code(&out[1]), "quota", "[{n}] 60 left behind + 50 > 100: {out:?}");
            assert!(fx.store.blob_puts() - puts >= 1, "[{n}] the child's bytes did reach put_blob before it trapped");
            assert!(fx.blob_ref(&x).is_none(), "[{n}] x untouched");
            assert!(fx.blob_ref(&home).is_none(), "[{n}] the trapped frame's write was discarded");
        }
    }
}

/// ADR-0152 D3: a call whose rise (through - credit + len - base) is not positive is never refused,
/// but the rise counts superseded bytes, so a second rewrite of a staged path is a rise. An owner
/// over its cap can shrink or rewrite once per invocation; the second rewrite in one tree is refused.
#[tokio::test]
async fn d3_a_second_rewrite_of_a_staged_path_is_a_rise() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        // Alice over her cap (60 + a reowned 80 = 140): 50 then 50 on the 60-byte home.
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fx_on(&wasm, &b, atomic).await;
            let (home, moved) = (fx.p("d3-home"), fx.p("d3-moved"));
            fx.seed(&home, json!({"a":"1"}), &fx.open).await;
            assert_eq!(
                go(&fx, &fx.b, "run", &home, &format!("setbytes text/plain {}", fill('a', 60))),
                ["ok"],
                "[{n}] control: alice's row holds 60"
            );
            assert_eq!(
                fx.put_bin(&fx.bob, &moved, "text/plain", &[b'm'; 80]).await.status,
                StatusCode::CREATED,
                "[{n}] control: bob's own 80"
            );
            let mut a = fx.attrs(&moved);
            a.insert("$owner".to_string(), fx.a.clone().into());
            a.insert("$policy".to_string(), fx.attrs(&home)["$policy"].clone());
            fx.st.store.put_attrs_owner_move(&moved, &a).expect("a reown ignores the cap");
            assert_eq!(held(&fx, &fx.a), 140, "[{n}] alice is over her cap by the reown");
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.b,
                "run",
                &home,
                &format!("setbytes text/plain {}\nsetbytes text/plain {}", fill('b', 50), fill('c', 50)),
            );
            assert_eq!(out[0], "ok", "[{n}] the first shrink is admitted over the cap: {out:?}");
            assert_eq!(
                code(&out[1]),
                "quota",
                "[{n}] the second rewrite in one tree counts the superseded 50: {out:?}"
            );
            assert_only_admitted_put(&fx, puts, &out, &n);
        }
        // Alice at exactly 60 held: 60 then 60 is a 60-byte rise on top of the 60 held.
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fx_on(&wasm, &b, atomic).await;
            let home = fx.p("d3b-home");
            fx.seed(&home, json!({"a":"1"}), &fx.open).await;
            assert_eq!(
                go(&fx, &fx.b, "run", &home, &format!("setbytes text/plain {}", fill('a', 60))),
                ["ok"],
                "[{n}] control: 60 committed"
            );
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.b,
                "run",
                &home,
                &format!("setbytes text/plain {}\nsetbytes text/plain {}", fill('b', 60), fill('c', 60)),
            );
            assert_eq!(out[0], "ok", "[{n}] a same-size rewrite is admitted: {out:?}");
            assert_eq!(
                code(&out[1]),
                "quota",
                "[{n}] 60 held + 60 superseded + 60 new − 60 credited = 120 > 100: {out:?}"
            );
            assert_only_admitted_put(&fx, puts, &out, &n);
        }
    }
}

/// H12 (verb): in-flight bytes are charged to the row's owner. Bob's buffered writes into alice's
/// objects count against alice and leave bob's own room alone; a `runs_as=owner` create counts
/// against the verb owner, not the caller (who already holds 60 of his own).
#[tokio::test]
async fn h12_in_flight_bytes_are_charged_to_the_rows_owner() {
    let Some(wasm) = have_probe() else { return };
    for b in capped(100) {
        let n = b.name;
        let fx = fx_on(&wasm, &b, true).await;
        let (home, x, y, z) = (fx.p("h12-home"), fx.p("h12-x"), fx.p("h12-y"), fx.p("h12-z"));
        for p in [&home, &x, &y] {
            fx.seed(p, json!({"a":"1"}), &fx.open).await;
        }
        let puts = fx.store.blob_puts();
        let out = go(
            &fx,
            &fx.b,
            "run",
            &home,
            &format!(
                "setbytesat {x} text/plain {}\nsetbytesat {y} text/plain {}\nsetbytesat {z} text/plain {}",
                fill('a', 60),
                fill('b', 50),
                fill('c', 50)
            ),
        );
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "quota", "[{n}] 60 + 50 charged to alice, the owner of x and y: {out:?}");
        assert_eq!(out[2], "ok", "[{n}] bob's own create is charged to bob, whose room is untouched: {out:?}");
        assert_only_admitted_put(&fx, puts, &out, n);
        assert_eq!((held(&fx, &fx.a), held(&fx, &fx.b)), (60, 50), "[{n}]");
    }
    for b in capped(100) {
        let n = b.name;
        let fx = fx_on(&wasm, &b, true).await;
        let (home, m1, m2, bobs) = (fx.p("h12o-home"), fx.p("h12o-m1"), fx.p("h12o-m2"), fx.p("h12o-bobs"));
        fx.seed(&home, json!({"a":"1"}), &fx.open).await;
        assert_eq!(
            fx.put_bin(&fx.bob, &bobs, "text/plain", &[b'q'; 60]).await.status,
            StatusCode::CREATED,
            "[{n}] control: bob holds 60 of his own"
        );
        let puts = fx.store.blob_puts();
        let out = go(
            &fx,
            &fx.b,
            "owner",
            &home,
            &format!("setbytesat {m1} text/plain {}\nsetbytesat {m2} text/plain {}", fill('a', 60), fill('b', 50)),
        );
        assert_eq!(out[0], "ok", "[{n}] a create charged to alice (not to bob, who holds 60): {out:?}");
        assert_eq!(
            code(&out[1]),
            "quota",
            "[{n}] runs_as=owner creates are charged to alice, so 60 + 50 is refused: {out:?}"
        );
        assert_only_admitted_put(&fx, puts, &out, n);
        assert_eq!((held(&fx, &fx.a), held(&fx, &fx.b)), (60, 60), "[{n}]");
    }
}

/// `compose_fx`, with the ops a `{` payload runs (the stored `hook-ops` property) seeded on `home`, so a
/// child call can stage several writes in one frame. `ops` may name paths made from the fixture.
async fn compose_fx_hook(wasm: &[u8], b: &Be, atomic: bool, tag: &str, ops: impl FnOnce(&T) -> String) -> (T, String) {
    let fx = fx_on(wasm, b, atomic).await;
    let home = fx.p(tag);
    let ops = ops(&fx);
    fx.seed(&home, json!({"a":"1","hook-ops":ops}), &fx.open).await;
    fx.deploy(wasm, "caller", "action", &format!("&object=allow&calls={home}:run")).await;
    (fx, home)
}

/// A: a child commits 60, then a second child rewrites the same path in the same tree. The committed
/// 60 stays pinned until the tree ends, so the rewrite is 60 held + 60 superseded + 60 > 100: a
/// later write that replaces a blob this tree committed puts that length back (ADR-0152 D3). Across
/// two invocations it is a plain same-size rewrite.
#[tokio::test]
async fn a_replacing_a_blob_the_tree_committed_counts_it_as_superseded() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let (fx, home) = compose_fx(&wasm, &b, atomic, "a1").await;
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.a,
                "caller",
                &home,
                &format!(
                    "call {home}:run setbytes text/plain {}\ncall {home}:run setbytes text/plain {}",
                    fill('a', 60),
                    fill('b', 60)
                ),
            );
            assert_eq!(out[0], "ok", "[{n}] the first child commits its 60: {out:?}");
            assert_eq!(code(&out[1]), "quota", "[{n}] the second child's rewrite counts the pinned 60: {out:?}");
            assert_eq!(fx.store.blob_puts() - puts, 1, "[{n}] the refused rewrite never reached put_blob");
            assert_eq!(held(&fx, &fx.a), 60, "[{n}]");
        }
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let (fx, home) = compose_fx(&wasm, &b, atomic, "a2").await;
            assert_eq!(
                go(&fx, &fx.a, "caller", &home, &format!("call {home}:run setbytes text/plain {}", fill('a', 60))),
                ["ok"],
                "[{n}] control"
            );
            let out =
                go(&fx, &fx.a, "caller", &home, &format!("call {home}:run setbytes text/plain {}", fill('b', 60)));
            assert_eq!(out, ["ok"], "[{n}] control: a separate tree rewrites at the same size: {out:?}");
            assert_eq!(held(&fx, &fx.a), 60, "[{n}]");
        }
    }
    // The committing (conditional) `set-bytes-at` reads the same ledger: after a child committed 60 on the
    // foreign `p`, the parent's own committing rewrite of `p` is a rise.
    for b in capped(100) {
        let n = b.name;
        let (fx, home) = compose_fx(&wasm, &b, false, "a3").await;
        let p = fx.p("a3-p");
        fx.seed(&p, json!({"a":"1"}), &fx.open).await;
        fx.deploy(&wasm, "callp", "action", &format!("&object=allow&calls={p}:run")).await;
        let puts = fx.store.blob_puts();
        let out = go(
            &fx,
            &fx.a,
            "callp",
            &home,
            &format!("call {p}:run setbytes text/plain {}\nsetbytesat {p} text/plain {}", fill('a', 60), fill('b', 60)),
        );
        assert_eq!(out[0], "ok", "[{n}] {out:?}");
        assert_eq!(code(&out[1]), "quota", "[{n}] the committing rewrite counts the 60 the tree committed: {out:?}");
        assert_eq!(fx.store.blob_puts() - puts, 1, "[{n}] the refused rewrite never reached put_blob");
    }
}

/// A child commits 60 at the foreign `p`; the parent's committing `set-bytes-at` then replaces it with 1
/// byte. The 60 stay pinned until the tree ends, so a later write counts them again: held 1 + pinned 60
/// + `x` 50 = 111 > 100 is refused, and 39 (exactly 100) is admitted (ADR-0152 D3).
#[tokio::test]
async fn a2_a_committing_set_bytes_at_puts_back_the_blob_the_tree_committed() {
    let Some(wasm) = have_probe() else { return };
    for (len, refused) in [(50usize, true), (39, false)] {
        for b in capped(100) {
            let n = format!("{} len={len}", b.name);
            let (fx, home) = compose_fx(&wasm, &b, false, "a2p").await;
            let (p, x) = (fx.p("a2p-p"), fx.p("a2p-x"));
            for q in [&p, &x] {
                fx.seed(q, json!({"a":"1"}), &fx.open).await;
            }
            fx.deploy(&wasm, "callp", "action", &format!("&object=allow&calls={p}:run")).await;
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.a,
                "callp",
                &home,
                &format!(
                    "call {p}:run setbytes text/plain {}\nsetbytesat {p} text/plain {}\nsetbytesat {x} text/plain {}",
                    fill('a', 60),
                    fill('b', 1),
                    fill('c', len)
                ),
            );
            assert_eq!(
                &out[..2],
                ["ok", "ok"],
                "[{n}] the child's 60 and the 1-byte replacement are admitted: {out:?}"
            );
            if refused {
                assert_eq!(
                    code(&out[2]),
                    "quota",
                    "[{n}] held 1 + the 60 the tree committed and replaced + 50 > 100: {out:?}"
                );
                assert_eq!(fx.store.blob_puts() - puts, 2, "[{n}] the refused x never reached put_blob");
            } else {
                assert_eq!(out[2], "ok", "[{n}] control: 1 + 60 + 39 is exactly the cap: {out:?}");
            }
        }
    }
}

/// B: a child's bound commit that the host drops silently (the object grew past its size cap between
/// the child's calls and its commit, so the merged write is over the cap) returns `Ok` but lands
/// nothing. Its bytes are not a committed blob, so they stay counted for the rest of the tree.
///
/// The drop is forced from verbs: `home` is seeded to leave a few KiB under the 1 MiB object cap;
/// child A stages `set p2` and a 30-byte blob (each call fits), then has child B commit `set p4` (fits);
/// A's own commit then no longer fits and is dropped. Nobody holds A's 30, so 30 pinned + `x` 71 > 100.
#[tokio::test]
async fn b_a_silently_dropped_commit_leaves_its_bytes_counted() {
    let Some(wasm) = have_probe() else { return };
    // Bytes under the object cap: p2 + the blob reference fits, p4 fits, p2 + p4 + reference does not.
    // With P the size of one property, the gap is P + reference <= slack < 2P + reference; the middle,
    // whatever the reference weighs (about 100 bytes), is P + P/2 + 100.
    const VALUE: usize = 4000;
    let prop = "p2".len() + crate::store::value_size(&json!(fill('2', VALUE)));
    let slack = prop + prop / 2 + 100;
    for (len, refused) in [(71usize, true), (70, false)] {
        for b in capped(100) {
            let n = format!("{} len={len}", b.name);
            let (fx, home) = compose_fx_hook(&wasm, &b, false, "b", |_| String::new()).await;
            // A is `caller` (it may call `run`); the root is `caller2` (it may call `caller`).
            fx.deploy(&wasm, "caller2", "action", &format!("&object=allow&calls={home}:caller")).await;
            let x = fx.p("b-x");
            fx.seed(&x, json!({"a":"1"}), &fx.open).await;
            let ops = format!(
                "set p2 {};;setbytes text/plain {};;call {home}:run set p4 {}",
                fill('2', VALUE),
                fill('c', 30),
                fill('4', VALUE)
            );
            let size = |fx: &T| {
                fx.attrs(&home)
                    .iter()
                    .filter(|(k, _)| *k != crate::provenance::ATTR)
                    .map(|(k, v)| k.len() + crate::store::value_size(v))
                    .sum::<usize>()
            };
            let put =
                |filler: usize| format!(r#"{{"f":"{}","hook-ops":"{ops}","$policy":{}}}"#, "x".repeat(filler), fx.open);
            assert!(fx.put_json(&fx.alice, &home, &put(0)).await.status.is_success(), "[{n}] setup");
            let base = size(&fx);
            let r = fx.put_json(&fx.alice, &home, &put(1024 * 1024 - slack - base)).await;
            assert!(r.status.is_success(), "[{n}] setup near the cap: {}", r.status);
            assert_eq!(size(&fx), 1024 * 1024 - slack, "[{n}] the object leaves exactly the slack");
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.a,
                "caller2",
                &home,
                &format!("call {home}:caller {{\nsetbytesat {x} text/plain {}", fill('q', len)),
            );
            let a = fx.attrs(&home);
            assert!(
                !a.contains_key("p2") && a.contains_key("p4") && fx.blob_ref(&home).is_none(),
                "[{n}] A's commit was dropped silently and B's landed (without this the case is vacuous): {out:?}"
            );
            assert_eq!(&out[..3], ["ok", "ok", "ok"], "[{n}] A and B reported success: {out:?}");
            if refused {
                assert_eq!(
                    code(&out[3]),
                    "quota",
                    "[{n}] A's 30 never landed, so they stay pinned: 30 + 71 > 100: {out:?}"
                );
                assert_eq!(fx.store.blob_puts() - puts, 1, "[{n}] only A's blob reached put_blob");
            } else {
                assert_eq!(out[3], "ok", "[{n}] control: 30 + 70 is exactly the cap: {out:?}");
            }
        }
    }
}

/// C: the committed charge of a shared object is credited once per tree however many frames stage it.
/// `home` holds 80; the parent stages 15; a child on `home` stages 15 and then writes `y`: 80 held + 30
/// staged - 80 credit + `y` fits up to 70, and 71 is refused. A second credit of the 80 would admit 71.
/// Atomic only: a committing `y` is decided by the store's own tally (80 held), which has no credit.
#[tokio::test]
async fn c_a_shared_objects_committed_charge_is_credited_once_across_frames() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [true] {
        for (len, refused) in [(71usize, true), (70, false)] {
            for b in capped(100) {
                let n = format!("{} atomic={atomic} len={len}", b.name);
                let (fx, home) = compose_fx_hook(&wasm, &b, atomic, "c", |fx| {
                    format!(
                        "setbytes text/plain {};;setbytesat {} text/plain {}",
                        fill('b', 15),
                        fx.p("c-y"),
                        fill('y', len)
                    )
                })
                .await;
                let y = fx.p("c-y");
                fx.seed(&y, json!({"a":"1"}), &fx.open).await;
                assert_eq!(
                    go(&fx, &fx.a, "run", &home, &format!("setbytes text/plain {}", fill('s', 80))),
                    ["ok"],
                    "[{n}] setup: 80 committed"
                );
                let puts = fx.store.blob_puts();
                let out = go(
                    &fx,
                    &fx.a,
                    "caller",
                    &home,
                    &format!("setbytes text/plain {}\ncall {home}:run {{", fill('a', 15)),
                );
                assert_eq!(out[0], "ok", "[{n}] {out:?}");
                assert_eq!(out[1], "ok", "[{n}] the child's 15 over the parent's 15 is admitted: {out:?}");
                if refused {
                    assert_eq!(code(&out[2]), "quota", "[{n}] 80 held + 30 staged - 80 credited + 71 > 100: {out:?}");
                    assert_eq!(fx.store.blob_puts() - puts, 2, "[{n}] the refused y never reached put_blob");
                } else {
                    assert_eq!(out[2], "ok", "[{n}] control: 70 is exactly the cap: {out:?}");
                }
            }
        }
    }
}

/// D: a frame that stages 10 on a path with a committed 50 and then traps gives the 50's credit back
/// (its stagings are gone) and keeps the 10 pinned. The parent then holds 50 + 10 pinned: a write of 41 is
/// refused, 40 is exactly the cap. A credit kept after the trap (-40 net) would admit 41.
#[tokio::test]
async fn d_a_trapped_frame_over_a_committed_path_releases_its_credit() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for (len, refused) in [(41usize, true), (40, false)] {
            for b in capped(100) {
                let n = format!("{} atomic={atomic} len={len}", b.name);
                let (fx, home) =
                    compose_fx_hook(&wasm, &b, atomic, "d", |_| format!("setbytes text/plain {};;trap", fill('t', 10)))
                        .await;
                let x = fx.p("d-x");
                fx.seed(&x, json!({"a":"1"}), &fx.open).await;
                assert_eq!(
                    go(&fx, &fx.a, "run", &home, &format!("setbytes text/plain {}", fill('s', 50))),
                    ["ok"],
                    "[{n}] setup: 50 committed"
                );
                let puts = fx.store.blob_puts();
                let out = go(
                    &fx,
                    &fx.a,
                    "caller",
                    &home,
                    &format!("call-catch {home}:run {{\nsetbytesat {x} text/plain {}", fill('q', len)),
                );
                assert_eq!(
                    code(&out[0]),
                    "probe-trap",
                    "[{n}] the child staged 10 and trapped (without this the case is vacuous): {out:?}"
                );
                if refused {
                    assert_eq!(code(&out[1]), "quota", "[{n}] 50 held + 10 pinned + 41 > 100: {out:?}");
                    assert_eq!(fx.store.blob_puts() - puts, 1, "[{n}] only the trapped 10 reached put_blob");
                } else {
                    assert_eq!(out[1], "ok", "[{n}] control: 50 + 10 + 40 is exactly the cap: {out:?}");
                }
            }
        }
    }
}

/// E: a conditional `set-bytes-at` commits over a path another frame is staging. The pre-tree 80 there
/// leaves `held` at that commit, so its credit ends with it: held 20 + the parent's pinned 10 + `x` 71 >
/// 100 is refused, and 70 is exactly the cap. A credit kept for the gone 80 (net -70) would admit 71.
#[tokio::test]
async fn e_a_conditional_commit_over_a_staged_path_ends_that_paths_credit() {
    let Some(wasm) = have_probe() else { return };
    for (len, refused) in [(71usize, true), (70, false)] {
        for b in capped(100) {
            let n = format!("{} len={len}", b.name);
            let fx = fx_on(&wasm, &b, false).await;
            let (home, q, x) = (fx.p("e-home"), fx.p("e-q"), fx.p("e-x"));
            for p in [&home, &q, &x] {
                fx.seed(p, json!({"a":"1"}), &fx.open).await;
            }
            fx.deploy(&wasm, "callp", "action", &format!("&object=allow&calls={q}:run")).await;
            assert_eq!(
                go(&fx, &fx.a, "run", &home, &format!("setbytes text/plain {}", fill('s', 80))),
                ["ok"],
                "[{n}] setup: 80 committed on home"
            );
            let puts = fx.store.blob_puts();
            let out = go(
                &fx,
                &fx.a,
                "callp",
                &home,
                &format!("setbytes text/plain {}\ncall {q}:run setbytesat {home} text/plain {}\nsetbytesat {x} text/plain {}", fill('a', 10), fill('m', 20), fill('x', len)),
            );
            assert_eq!(
                &out[..2],
                ["ok", "ok"],
                "[{n}] the parent's 10 and the child's committing 20 are admitted: {out:?}"
            );
            if refused {
                assert_eq!(code(&out[2]), "quota", "[{n}] held 20 + 10 pinned + 71 > 100: {out:?}");
                assert_eq!(fx.store.blob_puts() - puts, 2, "[{n}] the refused x never reached put_blob");
            } else {
                assert_eq!(out[2], "ok", "[{n}] control: 20 + 10 + 70 is exactly the cap: {out:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The cap across a lifecycle hook: a hook's tree counts what the call that fired it has staged.
// ---------------------------------------------------------------------------------------------

/// Which lifecycle hooks a row deploys, all running the probe.
#[derive(Clone, Copy, PartialEq)]
enum Hooks {
    /// On `h/{id}`, registered by alice.
    OnH,
    OnHBob,
    /// On every one-segment object.
    OnA,
}

/// One scenario on a capped store. Templates name objects as `{a}`, `{h}`, `{mk}`, ... and the n
/// bytes of [`own_fill`] for the letter c as `<cn>`.
struct Row {
    hooks: Hooks,
    /// Also deploy `run` on `h/{id}`.
    run_h: bool,
    /// Deploy `caller` with this one declared call.
    calls: Option<&'static str>,
    /// Register a native `{a}:nat` that does `set-at {h} hook-ops <this>`.
    native: Option<&'static str>,
    verb: &'static str,
    by_bob: bool,
    /// (object, `hook-ops`) stored before.
    seed: &'static [(&'static str, &'static str)],
    /// (object, value) stored before as binary.
    before: &'static [(&'static str, &'static str)],
    call: &'static str,
    /// `ok`, or the code of a refused line.
    out: &'static [&'static str],
    /// Every binary object left, with its length; the others hold none.
    stored: &'static [(&'static str, u64)],
    bob_owned: &'static [&'static str],
    /// Objects a hook must have left, proving it ran.
    exist: &'static [&'static str],
    marks: &'static [&'static str],
    /// Objects holding `k = v` afterwards.
    k: &'static [&'static str],
    /// Refused values, which must never have reached the blob store.
    refused: &'static [&'static str],
}

const ROW: Row = Row {
    hooks: Hooks::OnH,
    run_h: false,
    calls: None,
    native: None,
    verb: "run",
    by_bob: false,
    seed: &[],
    before: &[],
    call: "",
    out: &["ok", "ok"],
    stored: &[],
    bob_owned: &[],
    exist: &["h"],
    marks: &["ran"],
    k: &[],
    refused: &[],
};

const BINARY: [&str; 5] = ["a", "b", "x", "y", "z"];

fn obj(fx: &Fx, name: &str) -> String {
    match name {
        "h" => fx.p("h/1"),
        "g" => fx.p("h/g"),
        "h2" | "h3" | "h4" | "h5" => fx.p(&format!("h/{}", &name[1..])),
        _ => fx.p(name),
    }
}

/// The length of the binary value at `name`; the host keeps it as a decimal string.
fn stored_len(fx: &Fx, name: &str) -> Option<u64> {
    let (_, _, size) = fx.blob_ref(&obj(fx, name))?;
    Some(size.as_str().and_then(|n| n.parse().ok()).expect("a decimal $blob-size"))
}

/// n bytes named by the letter `c`, unlike any other fixture's: a shared database keeps one blob per content, so a
/// value another test stored would make a refused write look stored.
fn own_fill(fx: &Fx, c: char, n: usize) -> String {
    sha256(format!("{}/{c}", fx.root).as_bytes()).repeat(n.div_ceil(64))[..n].to_string()
}

/// Expand `{name}` to the object's path and `<cn>` to the n bytes of [`own_fill`] for c.
fn expand(fx: &Fx, template: &str) -> String {
    let mut s = template.to_string();
    for name in ["a", "b", "x", "y", "z", "h", "g", "mk", "h2", "h3", "h4", "h5"] {
        s = s.replace(&format!("{{{name}}}"), &obj(fx, name));
    }
    while let Some(i) = s.find('<') {
        let j = i + s[i..].find('>').expect("closed value template");
        let c = s[i + 1..].chars().next().expect("fill letter");
        let n: usize = s[i + 2..j].parse().expect("fill length");
        s.replace_range(i..=j, &own_fill(fx, c, n));
    }
    s
}

async fn deploy_at(fx: &Fx, wasm: &[u8], route: &str, token: &str) {
    let q = format!("verb={}/{route}&kind=action&exec=public&wall_ms=30000&object=allow", fx.root);
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?{q}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(wasm.to_vec()))
        .unwrap();
    let resp = crate::grants::test_router(&fx.st).oneshot(req).await.expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "deploy {route}: {}", String::from_utf8_lossy(&body));
}

/// Seed the objects, then deploy the hooks and callers, so setup fires nothing.
async fn arrange(fx: &T, wasm: &[u8], row: &Row, n: &str) {
    fx.seed(&obj(fx, "mk"), json!({"n":"1"}), &fx.open).await;
    for (name, ops) in row.seed {
        fx.seed(&obj(fx, name), json!({"hook-ops": expand(fx, ops)}), &fx.open).await;
    }
    for (name, value) in row.before {
        let out = go(fx, &fx.a, "run", &obj(fx, name), &format!("setbytes text/plain {}", expand(fx, value)));
        assert_eq!(out, ["ok"], "[{n}] setup: {name} stored");
    }
    match row.hooks {
        Hooks::OnH | Hooks::OnHBob => {
            // Public read handed down, so a hook of bob's may read alice's objects below. Planted with no
            // owner, so no tally or cap counts it.
            let rule = r#"{"read":["public"],"inherit":["read"]}"#;
            let folder: crate::store::Attrs = [("$policy".to_string(), rule.into())].into_iter().collect();
            fx.st.store.put_attrs(&fx.p("h"), &folder).expect("plant the folder");
            let token = if row.hooks == Hooks::OnH { &fx.alice } else { &fx.bob };
            for hook in ["onCreate", "onChange"] {
                deploy_at(fx, wasm, &format!("h/{{id}}:{hook}"), token).await;
            }
        }
        Hooks::OnA => {
            for hook in ["onCreate", "onChange"] {
                fx.deploy(wasm, hook, "action", "&object=allow").await;
            }
        }
    }
    if row.run_h {
        deploy_at(fx, wasm, "h/{id}:run", &fx.alice).await;
    }
    if let Some(script) = row.native {
        let mut spec = crate::wasm_exec::NativeVerbSpec::new(
            VerbKind::Action,
            crate::policy::Policy {
                owner: fx.a.clone(),
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Public],
                write: vec![crate::policy::Subject::Owner],
            },
        );
        spec.granted_data = true;
        let (h, script) = (obj(fx, "h"), expand(fx, script));
        fx.exec.register_native_verb(
            &format!("{}:nat", obj(fx, "a")),
            spec,
            Arc::new(move |ctx| {
                ctx.set_at(&h, "hook-ops", &script)?;
                Ok(b"ok".to_vec())
            }),
        );
    }
    if let Some(call) = row.calls {
        fx.deploy(wasm, "caller", "action", &format!("&object=allow&calls={}", expand(fx, call))).await;
    }
}

/// Run `row` at each level on each backend.
async fn check(levels: &[bool], row: Row) {
    let Some(wasm) = have_probe() else { return };
    for &atomic in levels {
        for b in capped(100) {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = fx_on(&wasm, &b, atomic).await;
            arrange(&fx, &wasm, &row, &n).await;
            let who = if row.by_bob { &fx.b } else { &fx.a };
            let out: Vec<String> = go(&fx, who, row.verb, &obj(&fx, "a"), &expand(&fx, row.call))
                .into_iter()
                .map(|l| if code(&l).is_empty() { l } else { code(&l).to_string() })
                .collect();
            assert_eq!(out, row.out, "[{n}] what the call saw");
            for name in BINARY {
                let size = stored_len(&fx, name);
                let want = row.stored.iter().find(|(s, _)| *s == name).map(|(_, len)| *len);
                assert_eq!(size, want, "[{n}] bytes stored at {name}");
            }
            let total = |bob: bool| -> u64 {
                row.stored.iter().filter(|(s, _)| row.bob_owned.contains(s) == bob).map(|(_, len)| *len).sum()
            };
            assert_eq!(held(&fx, &fx.a), total(false), "[{n}] alice's stored bytes");
            assert_eq!(held(&fx, &fx.b), total(true), "[{n}] bob's stored bytes");
            for name in row.exist {
                assert!(!fx.attrs(&obj(&fx, name)).is_empty(), "[{n}] {name} exists, so the hook had an object");
            }
            for mark in row.marks {
                assert_eq!(fx.attrs(&obj(&fx, "mk")).str_of(mark), Some("1"), "[{n}] the hook ran: {mark}");
            }
            for name in row.k {
                assert_eq!(fx.attrs(&obj(&fx, name)).str_of("k"), Some("v"), "[{n}] {name}.k was written");
            }
            for value in row.refused {
                let sha = sha256(expand(&fx, value).as_bytes());
                assert!(!fx.blob_present(&sha), "[{n}] a refused write must not reach put_blob");
            }
        }
    }
}

const C: &[bool] = &[false];
const A: &[bool] = &[true];
const C_AND_A: &[bool] = &[false, true];

const STAGE_60_THEN_HOOK_50: &str =
    "setbytes text/plain <a60>\nsetat {h} hook-ops setbytesat {x} text/plain <x50>;;setat {mk} ran 1";
const STAGE_60_THEN_HOOK_40: &str =
    "setbytes text/plain <a60>\nsetat {h} hook-ops setbytesat {x} text/plain <x40>;;setat {mk} ran 1";

#[tokio::test]
async fn a_hook_is_refused_the_bytes_its_firing_call_has_staged() {
    check(C, Row { call: STAGE_60_THEN_HOOK_50, stored: &[("a", 60)], refused: &["<x50>"], ..ROW }).await;
}

#[tokio::test]
async fn a_hook_may_use_exactly_the_room_the_firing_call_left() {
    check(C, Row { call: STAGE_60_THEN_HOOK_40, stored: &[("a", 60), ("x", 40)], ..ROW }).await;
}

#[tokio::test]
async fn a_hook_keeps_the_callers_credit_for_a_rewrite_of_a_stored_value() {
    let call = "setbytes text/plain <a60>\nsetat {h} hook-ops setbytesat {x} text/plain <x30>;;setat {mk} ran 1";
    check(C, Row { before: &[("a", "<p60>")], call, stored: &[("a", 60), ("x", 30)], ..ROW }).await;
}

#[tokio::test]
async fn a_hook_is_counted_over_the_committed_charge_of_a_staged_path() {
    let call = "setbytes text/plain <a10>\nsetat {h} hook-ops setbytes text/plain <h50>;;set k v;;setat {mk} ran 1";
    let row = Row { before: &[("a", "<p60>")], call, stored: &[("a", 10)], k: &["h"], refused: &["<h50>"], ..ROW };
    check(C, row).await;
}

#[tokio::test]
async fn a_hook_does_not_count_the_callers_superseded_bytes() {
    let call = "setbytes text/plain <a60>\nsetbytes text/plain <d30>\n\
                setat {h} hook-ops setbytesat {x} text/plain <x40>;;setat {mk} ran 1";
    check(C, Row { call, out: &["ok", "ok", "ok"], stored: &[("a", 30), ("x", 40)], ..ROW }).await;
}

/// The hook takes the stored value away, so the caller's staged rewrite of it has no credit left.
fn removal_after_staging(call: &'static str) -> Row {
    Row {
        before: &[("a", "<p60>")],
        call,
        out: &["ok", "ok", "quota"],
        stored: &[("a", 90)],
        refused: &["<y50>"],
        ..ROW
    }
}

#[tokio::test]
async fn a_value_removed_by_a_hook_ends_the_callers_credit_for_it() {
    let call = "setbytes text/plain <a90>\nsetat {h} hook-ops rmbytesat {a};;setat {mk} ran 1\n\
                setbytesat {y} text/plain <y50>";
    check(C, removal_after_staging(call)).await;
}

#[tokio::test]
async fn an_object_deleted_by_a_hook_ends_the_callers_credit_for_it() {
    let call = "setbytes text/plain <a90>\nsetat {h} hook-ops delat {a};;setat {mk} ran 1\n\
                setbytesat {y} text/plain <y50>";
    check(C, removal_after_staging(call)).await;
}

#[tokio::test]
async fn a_value_removed_by_a_hook_before_the_path_is_staged_gives_no_credit() {
    let call = "setat {h} hook-ops rmbytesat {a};;setat {mk} ran 1\nsetbytes text/plain <a90>\n\
                setbytesat {y} text/plain <y50>";
    check(C, removal_after_staging(call)).await;
}

#[tokio::test]
async fn a_rewrite_of_a_value_a_hook_removed_is_counted_in_full() {
    let call = "setat {h} hook-ops rmbytesat {a};;setbytesat {x} text/plain <x50>;;setat {mk} ran 1\n\
                setbytes text/plain <a60>";
    let row = Row {
        before: &[("a", "<p60>")],
        call,
        out: &["ok", "quota"],
        stored: &[("x", 50)],
        refused: &["<a60>"],
        ..ROW
    };
    check(C, row).await;
}

#[tokio::test]
async fn a_hooks_smaller_rewrite_of_a_staged_path_keeps_the_callers_credit() {
    let call = "setbytes text/plain <a40>\nsetat {h} hook-ops setbytesat {a} text/plain <q30>;;setat {mk} ran 1\n\
                setbytesat {y} text/plain <y50>";
    let row = Row { before: &[("a", "<p30>")], call, out: &["ok", "ok", "ok"], stored: &[("a", 40), ("y", 50)], ..ROW };
    check(C, row).await;
}

#[tokio::test]
async fn a_hook_at_commit_does_not_count_the_written_bytes_twice() {
    let call = "set hook-ops setbytesat {x} text/plain <x40>;;setat {mk} ran 1\nsetbytes text/plain <a60>";
    let row = Row { hooks: Hooks::OnA, call, stored: &[("a", 60), ("x", 40)], exist: &[], ..ROW };
    check(C, row).await;
}

#[tokio::test]
async fn a_hook_at_an_atomic_commit_does_not_count_any_written_path_twice() {
    let call = "set hook-ops setbytesat {x} text/plain <x40>;;setat {mk} ran 1\nsetbytes text/plain <a30>\n\
                setbytesat {b} text/plain <b30>";
    let stored = &[("a", 30), ("b", 30), ("x", 40)];
    let row = Row { hooks: Hooks::OnA, call, out: &["ok", "ok", "ok"], stored, exist: &[], ..ROW };
    check(A, row).await;
}

#[tokio::test]
async fn a_composed_writes_hook_counts_the_parents_staged_rewrite() {
    let row = Row {
        hooks: Hooks::OnA,
        calls: Some("{b}:run"),
        verb: "caller",
        seed: &[("a", "setbytesat {y} text/plain <y40>;;setat {mk} ran 1")],
        before: &[("a", "<p60>")],
        call: "setbytes text/plain <a90>\ncall {b}:run setbytesat {a} text/plain <q10>",
        stored: &[("a", 90)],
        exist: &[],
        refused: &["<y40>"],
        ..ROW
    };
    check(C, row).await;
}

#[tokio::test]
async fn a_hook_of_a_hook_counts_the_original_calls_staged_bytes() {
    let call = "setbytes text/plain <a60>\nsetat {h} hook-ops \
                setatj {g} hook-ops \"setbytesat {x} text/plain <x50>\\nsetat {mk} inner 1\";;setat {mk} ran 1";
    let row =
        Row { call, stored: &[("a", 60)], exist: &["h", "g"], marks: &["ran", "inner"], refused: &["<x50>"], ..ROW };
    check(C, row).await;
}

#[tokio::test]
async fn a_composed_commits_hook_counts_the_parents_staged_bytes() {
    let row = Row {
        run_h: true,
        calls: Some("{h}:run"),
        verb: "caller",
        seed: &[("h", "setbytesat {x} text/plain <x50>;;setat {mk} ran 1")],
        call: "setbytes text/plain <a60>\ncall {h}:run set k v",
        stored: &[("a", 60)],
        k: &["h"],
        refused: &["<x50>"],
        ..ROW
    };
    check(C_AND_A, row).await;
}

#[tokio::test]
async fn another_registrants_hook_does_not_count_the_callers_bytes() {
    let row = Row {
        hooks: Hooks::OnHBob,
        call: STAGE_60_THEN_HOOK_50,
        stored: &[("a", 60), ("x", 50)],
        bob_owned: &["x"],
        ..ROW
    };
    check(C, row).await;
}

#[tokio::test]
async fn a_hook_under_an_owner_switch_counts_the_owners_staged_bytes() {
    let row = Row {
        verb: "owner",
        by_bob: true,
        call: STAGE_60_THEN_HOOK_50,
        stored: &[("a", 60)],
        refused: &["<x50>"],
        ..ROW
    };
    check(C_AND_A, row).await;
}

#[tokio::test]
async fn a_hook_does_not_count_another_principals_staged_bytes() {
    let row = Row {
        run_h: true,
        calls: Some("{h}:run"),
        verb: "caller",
        by_bob: true,
        seed: &[("h", "setbytesat {x} text/plain <x50>;;setat {mk} ran 1")],
        call: "setbytesat {b} text/plain <b60>\ncall {h}:run set k v",
        stored: &[("b", 60), ("x", 50)],
        bob_owned: &["b"],
        k: &["h"],
        ..ROW
    };
    check(A, row).await;
}

#[tokio::test]
async fn a_trapping_hooks_committed_write_is_counted_by_the_firing_call() {
    let call = "setbytes text/plain <a40>\n\
                setat {h} hook-ops setbytes text/plain <h50>;;setbytesat {x} text/plain <x10>;;trap\n\
                setbytesat {y} text/plain <y50>";
    let row = Row { call, out: &["ok", "ok", "ok"], stored: &[("a", 40), ("x", 10), ("y", 50)], marks: &[], ..ROW };
    check(C, row).await;
}

#[tokio::test]
async fn an_identical_value_at_a_second_object_is_counted_in_the_hook() {
    let call = "setbytes text/plain <a60>\nsetat {h} hook-ops setbytesat {x} text/plain <a60>;;setat {mk} ran 1";
    check(C, Row { call, stored: &[("a", 60)], ..ROW }).await;
}

#[tokio::test]
async fn an_identical_rewrite_of_the_staged_object_is_admitted_in_the_hook() {
    let call = "setbytes text/plain <a60>\nsetat {h} hook-ops setbytesat {a} text/plain <a60>;;setat {mk} ran 1";
    check(C, Row { call, stored: &[("a", 60)], ..ROW }).await;
}

#[tokio::test]
async fn a_hook_may_rewrite_another_stored_object_beside_the_callers_bytes() {
    let call = "setbytes text/plain <a40>\nsetat {h} hook-ops setbytesat {x} text/plain <x35>;;setat {mk} ran 1";
    let row =
        Row { before: &[("x", "<p40>"), ("z", "<q20>")], call, stored: &[("a", 40), ("x", 35), ("z", 20)], ..ROW };
    check(C, row).await;
}

/// A native verb writes no bytes itself, so a wasm caller stages them and the native's write fires the hook.
fn through_native(script: &'static str) -> Row {
    Row {
        calls: Some("{a}:nat"),
        native: Some(script),
        verb: "caller",
        call: "setbytes text/plain <a60>\ncall {a}:nat go",
        ..ROW
    }
}

#[tokio::test]
async fn a_hook_fired_by_a_native_write_is_refused_the_callers_staged_bytes() {
    let row = through_native("setbytesat {x} text/plain <x50>;;setat {mk} ran 1");
    check(C, Row { stored: &[("a", 60)], refused: &["<x50>"], ..row }).await;
}

#[tokio::test]
async fn a_hook_fired_by_a_native_write_may_use_the_room_left() {
    let row = through_native("setbytesat {x} text/plain <x40>;;setat {mk} ran 1");
    check(C, Row { stored: &[("a", 60), ("x", 40)], ..row }).await;
}

/// The hook's rewrite of `a` and its new `y` come after a composed commit, inside the caller's staged 80.
fn after_composed_commit(script: &'static [(&'static str, &'static str)]) -> Row {
    Row {
        run_h: true,
        calls: Some("{h}:run"),
        verb: "caller",
        seed: script,
        before: &[("a", "<p60>")],
        call: "setbytes text/plain <a80>\ncall {h}:run set k v",
        k: &["h"],
        ..ROW
    }
}

#[tokio::test]
async fn a_hooks_smaller_rewrite_gives_no_room_below_the_callers_staged_size() {
    let row = after_composed_commit(&[(
        "h",
        "setbytesat {a} text/plain <q30>;;setbytesat {y} text/plain <y50>;;setat {mk} ran 1",
    )]);
    check(A, Row { stored: &[("a", 80)], refused: &["<y50>"], ..row }).await;
}

#[tokio::test]
async fn a_hook_may_use_the_room_above_the_callers_staged_size() {
    let row = after_composed_commit(&[(
        "h",
        "setbytesat {a} text/plain <q50>;;setbytesat {y} text/plain <y20>;;setat {mk} ran 1",
    )]);
    check(A, Row { stored: &[("a", 80), ("y", 20)], ..row }).await;
}

#[tokio::test]
async fn a_child_commit_of_a_staged_path_is_not_counted_twice_in_its_hook() {
    let row = Row {
        hooks: Hooks::OnA,
        calls: Some("{a}:run"),
        verb: "caller",
        seed: &[("a", "setbytesat {x} text/plain <x75>;;setat {mk} ran 1")],
        before: &[("a", "<p80>")],
        call: "setbytes text/plain <a15>\ncall {a}:run setbytes text/plain <d15>",
        stored: &[("a", 15), ("x", 75)],
        exist: &[],
        ..ROW
    };
    check(C_AND_A, row).await;
}

/// The call of the refused-hook case with the hook not running: only the caller's own write lands.
fn assert_call_unchanged(fx: &Fx, a: &str, out: &[String], n: &str) {
    assert_eq!(out, ["ok", "ok"], "[{n}]");
    assert_eq!(stored_len(fx, "a"), Some(60), "[{n}] a");
    assert!(fx.blob_ref(&obj(fx, "x")).is_none(), "[{n}] x");
    assert!(!fx.attrs(&obj(fx, "h")).is_empty(), "[{n}] h");
    assert_eq!(held(fx, a), 60, "[{n}]");
}

#[tokio::test]
async fn a_switched_off_or_paused_hook_leaves_the_call_unchanged() {
    let Some(wasm) = have_probe() else { return };
    for paused in [false, true] {
        for b in capped(100) {
            let n = format!("{} paused={paused}", b.name);
            let fx = fx_on(&wasm, &b, false).await;
            arrange(&fx, &wasm, &ROW, &n).await;
            let (a, call) = (obj(&fx, "a"), expand(&fx, STAGE_60_THEN_HOOK_50));
            let out = if paused {
                for hook in ["onCreate", "onChange"] {
                    let route = format!("{}/h/{{id}}:{hook}", fx.root);
                    let rec = fx.st.store.deployment(&route).expect("read record").expect("deployment record");
                    let mut v = serde_json::to_value(&rec).expect("record to json");
                    v["paused"] = json!(true);
                    let rec: crate::store::DeploymentRecord = serde_json::from_value(v).expect("record from json");
                    fx.st.store.put_deployment(&rec).expect("write paused record");
                    fx.exec.reload_route(&route);
                }
                go(&fx, &fx.a, "run", &a, &call)
            } else {
                let mut off = WasmtimeExecutor::new(fx.st.store.clone()).expect("executor");
                off.set_hooks_enabled(false);
                let payload = format!("multi\n{call}").into_bytes();
                let out = off
                    .invoke(&format!("{a}:run"), Some(VerbKind::Action), &principal(&fx.a), payload)
                    .expect("invoke with hooks off");
                String::from_utf8_lossy(&out).lines().map(String::from).collect()
            };
            assert_call_unchanged(&fx, &fx.a, &out, &n);
            assert_eq!(fx.attrs(&obj(&fx, "mk")).str_of("ran"), None, "[{n}] the hook did not run");
        }
    }
}

#[tokio::test]
async fn a_hook_past_the_depth_limit_leaves_the_call_unchanged() {
    let Some(wasm) = have_probe() else { return };
    let row = Row {
        seed: &[
            ("h2", "setat {h3} k v"),
            ("h3", "setat {h4} k v"),
            ("h4", "setat {h5} k v;;setat {mk} fourth 1"),
            ("h5", "setbytesat {x} text/plain <x50>;;setat {mk} fifth 1"),
        ],
        ..ROW
    };
    for b in capped(100) {
        let n = b.name;
        let fx = fx_on(&wasm, &b, false).await;
        arrange(&fx, &wasm, &row, n).await;
        let call = "setbytes text/plain <a60>\nsetat {h} hook-ops setat {h2} k v";
        let out = go(&fx, &fx.a, "run", &obj(&fx, "a"), &expand(&fx, call));
        assert_call_unchanged(&fx, &fx.a, &out, n);
        assert_eq!(fx.attrs(&obj(&fx, "mk")).str_of("fourth"), Some("1"), "[{n}] the chain reached the limit");
        assert_eq!(fx.attrs(&obj(&fx, "mk")).str_of("fifth"), None, "[{n}] the hook past it did not run");
    }
}

/// A commit that fired a hook reads the staged object no more often with a cap than without one.
#[tokio::test]
async fn a_capped_commit_reads_no_row_back_after_its_hook() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        let mut reads = Vec::new();
        for cap in [None, Some(100)] {
            let store: Arc<dyn Store> = Arc::new(MemStore::with_caps(None, cap));
            let fx = Fx::new(&wasm, store, Opts { atomic, ..Opts::default() }).await;
            fx.deploy(&wasm, "onCreate", "action", "&object=allow").await;
            let a = fx.p("a");
            let before = fx.fault.get_attrs_log().len();
            let out = fx.run("alice", "run", &a, &format!("setbytes text/plain {}", fill('a', 10)));
            assert_eq!(out, ["ok"], "atomic={atomic} cap={cap:?}");
            let log = fx.fault.get_attrs_log();
            reads.push(log[before..].iter().filter(|p| **p == a).count());
        }
        assert!(reads[0] > 0, "atomic={atomic}: the spy saw the staged object's reads");
        assert_eq!(reads[1], reads[0], "atomic={atomic}: get_attrs of the staged object, capped vs uncapped");
    }
}

/// A child's `@shared` write fails, so its blob is not stored either: the tree counts the bytes at most once and
/// the owner holds none of them.
#[tokio::test]
async fn a_frame_whose_shared_write_failed_stores_no_blob_and_is_not_counted_twice() {
    let Some(wasm) = have_probe() else { return };
    for b in capped(100) {
        let n = b.name;
        let fx = fx_on(&wasm, &b, false).await;
        let (a, child, x) = (obj(&fx, "a"), obj(&fx, "b"), obj(&fx, "x"));
        let ops = expand(&fx, "setbytes text/plain <b40>;;set s v");
        fx.seed(&child, json!({"hook-ops": ops}), &fx.open).await;
        let decl = br#"{"dataProperties":[{"name":"s","scope":"shared"}]}"#.to_vec();
        let path = format!("{}/{{id}}:run/props", fx.root);
        let r = fx.http("PUT", &path, Some(&fx.alice), Some("application/json"), decl).await;
        assert!(r.status.is_success(), "[{n}] declare the shared property: {}", r.status);
        fx.deploy(&wasm, "caller", "action", &format!("&object=allow&calls={child}:run")).await;
        fx.fault.fail_put_attrs(&format!("@shared/{}/{{id}}", fx.root));
        let call = format!("call-catch {child}:run {{\nsetbytesat {x} text/plain {}", fill('x', 50));
        let out = go(&fx, &fx.a, "caller", &a, &call);
        assert_eq!(fx.fault.injected(), 1, "[{n}] the shared write was failed: {out:?}");
        assert_eq!(code(&out[0]), "unavailable", "[{n}] {out:?}");
        // The reference is stored with the shared row or not at all.
        assert!(fx.blob_ref(&child).is_none(), "[{n}] the child's bytes did not land");
        assert_eq!(out[1], "ok", "[{n}] 40 staged + 50 fits under 100: {out:?}");
        assert_eq!(held(&fx, &fx.a), 50, "[{n}] only the caller's own write is charged");
    }
}
