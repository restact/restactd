//! restactd#2137: a frame that runs with lent authority runs only code its owner wrote with a
//! full-authority credential (a `runs_as=owner` switch, a lifecycle hook's root, a schedule or
//! subscription firing). Child of [`super`] (`delegation_stamp_tests`), reusing its world.
//! Every test name is `lent_...` in this module: `cargo test -p restactd --lib delegation_stamp_tests::lent::`.
//!
//! Every cell asserts a control (the owner-written code runs, the grantee's replacement is accepted and
//! runs for a direct caller) BEFORE the step the rule changes, so a red run names the missing refusal and
//! not a broken harness. Observation is over HTTP, the two registration sweep seams and the stored
//! record's JSON (`code_full_authority`, `code_written_delegated`), never a Rust field.
//!
//! Cells ending in `_under_process_isolation` run the same core with a worker process:
//! `cargo test -p restactd --lib process_isolation` selects them with the other isolation copies.

use super::*;

const D503: &str = "a verb in this request would run with lent authority, but its code was not written by its owner; this lasts until its owner saves the code again";
const D403: &str = "a verb in this request would run with lent authority, but its code was written under a delegation; this lasts until its owner saves the code again with their own credential";

macro_rules! cell {
    ($name:ident, $core:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            for b in bk() {
                let Some(w) = W::new(b.store.clone()) else {
                    return;
                };
                $core(&w).await;
            }
        }
    };
}

macro_rules! cell_iso {
    ($name:ident, $core:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            let Some(w) = W::process_isolated() else {
                return;
            };
            $core(&w).await;
        }
    };
}

macro_rules! cell_atomic {
    ($name:ident, $core:ident) => {
        #[tokio::test(flavor = "multi_thread")]
        async fn $name() {
            for b in bk() {
                let Some(w) = atomic_world(b.store.clone()) else {
                    return;
                };
                $core(&w).await;
            }
        }
    };
}

// ---- fixture ----------------------------------------------------------------

/// The child writes its label on its own bound object, so a run is observable beyond the response.
fn child_src(label: &str) -> String {
    format!(r#"function invoke(i){{ obj.set("ran","{label}"); return "{label}"; }}"#)
}

/// A function child: no writes, only a label.
fn fn_src(label: &str) -> String {
    format!(r#"function invoke(i){{ return "{label}"; }}"#)
}

/// Composes `route` and passes its result, or its refusal, up.
fn pass_src(route: &str) -> String {
    format!(r#"function invoke(i){{ return compose("{route}",""); }}"#)
}

/// A world whose executor commits a call tree's writes together (RESTACT_CONSISTENCY=atomic-invocation).
fn atomic_world(store: Arc<dyn crate::store::Store>) -> Option<W> {
    if !have_runner() {
        return None;
    }
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(true);
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    Some(W::from(finish(st, &store), store, None))
}

/// A subject and its bearer.
fn person(prefix: &str) -> (String, String) {
    let s = uniq(prefix);
    let t = token(&s);
    (s, t)
}

struct L {
    at: String,
    bob: String,
    bt: String,
    /// alice's `runs_as=owner` parent `<p>:run` composes her caller-run child `<c>:run`.
    p: String,
    c: String,
}

impl L {
    fn parent(&self) -> String {
        format!("{}:run", self.p)
    }
    fn child(&self) -> String {
        format!("{}:run", self.c)
    }
}

/// alice's `write`-share on `route` to `sub` (the policy read back and rewritten, so nothing else changes).
async fn share_write(w: &W, at: &str, route: &str, sub: &str) {
    let g = w.req("GET", &format!("/act/{route}/policy"), Some(at), None).await;
    assert_eq!(g.status, StatusCode::OK, "policy {route}: {}", g.text);
    let mut pol = g.json.clone();
    pol["write"] = json!(["owner", format!("sub:{sub}")]);
    let r = w.req("PUT", &format!("/act/{route}/policy"), Some(at), Some(pol)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "share {route}: {}", r.text);
}

/// alice, bob, the parent and the child; the child written by alice. bob holds `write` on it when `share`.
async fn world(w: &W, share: bool) -> L {
    let (_alice, at, bob, bt) = pair();
    let (p, c) = (uniq("lp"), uniq("lc"));
    w.obj(&at, &p).await;
    w.obj(&at, &c).await;
    w.must_deploy(&at, &format!("{c}:run"), "kind=action&exec=owner", &child_src("alice-v1")).await;
    w.must_deploy(
        &at,
        &format!("{p}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={c}:run"),
        &pass_src(&format!("{c}:run")),
    )
    .await;
    if share {
        share_write(w, &at, &format!("{c}:run"), &bob).await;
    }
    L { at, bob, bt, p, c }
}

/// A `PUT :verb/code` by `tok`, asserted accepted: the replacement itself stays allowed.
async fn put_code(w: &W, tok: &str, route: &str, src: &str, what: &str) {
    let r = w.src("PUT", &format!("/act/{route}/code"), tok, src).await;
    assert!(r.status.is_success(), "{what}: PUT {route}/code: {} {}", r.status, r.text);
}

/// The owner saves the current code again with her own bearer: the bytes are read back and written unchanged.
async fn resave(w: &W, at: &str, route: &str) {
    let g = w.req("GET", &format!("/act/{route}/code"), Some(at), None).await;
    assert_eq!(g.status, StatusCode::OK, "GET {route}/code: {}", g.text);
    assert!(g.text.contains("function invoke"), "the code body: {}", g.text);
    put_code(w, at, route, &g.text, "re-save").await;
}

async fn run(w: &W, tok: Option<&str>, route: &str) -> Resp {
    w.req("POST", &format!("/act/{route}"), tok, Some(json!({}))).await
}

fn body_of(r: &Resp) -> String {
    r.text.trim().trim_matches('"').to_string()
}

fn ran(r: &Resp, label: &str, what: &str) {
    assert_eq!(r.status, StatusCode::OK, "{what}: {} {}", r.status, r.text);
    assert!(r.text.contains(label), "{what}: want {label}, got {}", r.text);
}

/// A refusal minted by the host: status, code, the fixed sentence (it names no route or principal), no `Retry-After`.
fn refused(r: &Resp, status: StatusCode, want: &str, detail: &str, what: &str) {
    assert_eq!(r.status, status, "{what}: want {status} {want}, got {}: {}", r.status, r.text);
    assert_eq!(code(r), want, "{what}: {}", r.text);
    assert!(r.json.get("restact_bound_by").is_none(), "{what}: a code-writer refusal names no grant: {}", r.text);
    assert_eq!(r.json["detail"].as_str(), Some(detail), "{what}: the fixed detail: {}", r.text);
    assert!(!r.headers.contains_key("retry-after"), "{what}: a refusal that only the owner ends has no Retry-After");
    // The detail names no route (restact#266): every route here has a slash, and the sentence has none.
    assert!(
        !detail.contains('/') && !r.json["detail"].as_str().unwrap_or("").contains('/'),
        "{what}: the detail carries a route: {}",
        r.text
    );
}

fn not_written_by_owner(r: &Resp, what: &str) {
    refused(r, StatusCode::SERVICE_UNAVAILABLE, "unavailable", D503, what);
}

fn written_under_delegation(r: &Resp, what: &str) {
    refused(r, StatusCode::FORBIDDEN, "delegation-bound", D403, what);
}

async fn marker(w: &W, l: &L) -> String {
    w.text(&l.at, &l.c, "ran").await
}

// ---- C1 control ---------------------------------------------------------------

async fn control(w: &W) {
    let l = world(w, true).await;
    let carol = token(&uniq("carol"));
    for (who, tok) in [
        ("carol", Some(carol.as_str())),
        ("bob", Some(l.bt.as_str())),
        ("alice", Some(l.at.as_str())),
        ("anonymous", None),
    ] {
        ran(&run(w, tok, &l.parent()).await, "alice-v1", &format!("control: {who} calls the parent"));
    }
    assert_eq!(marker(w, &l).await, "alice-v1", "control: the child ran with alice's authority");
}
cell!(lent_c1_an_owner_written_child_runs_under_the_switch, control);
cell_iso!(lent_c1_an_owner_written_child_runs_under_the_switch_under_process_isolation, control);

// ---- C2 / C19 / C20 a write grantee's replacement ----------------------------------

async fn grantee_replacement(w: &W) {
    let l = world(w, true).await;
    ran(&run(w, Some(&l.bt), &l.parent()).await, "alice-v1", "control: before the replacement");
    put_code(w, &l.bt, &l.child(), &child_src("bob-v2"), "bob's replacement (his share allows it)").await;
    // Control: the replacement is live for a direct run by the one principal the child admits.
    assert_eq!(body_of(&run(w, Some(&l.at), &l.child()).await), "bob-v2", "control: alice runs the new code directly");
    let carol = token(&uniq("carol"));
    let before = marker(w, &l).await;
    for (who, tok) in [
        ("carol", Some(carol.as_str())),
        ("bob", Some(l.bt.as_str())),
        ("alice", Some(l.at.as_str())),
        ("anonymous", None),
    ] {
        let r = run(w, tok, &l.parent()).await;
        not_written_by_owner(&r, &format!("{who} calls the parent over bob's code"));
    }
    assert_eq!(
        marker(w, &l).await,
        before,
        "the replaced child did not run: nothing of it executed under the lent switch"
    );
}
cell!(lent_c2_a_write_grantees_replacement_is_refused_under_the_switch, grantee_replacement);
cell_iso!(
    lent_c2_a_write_grantees_replacement_is_refused_under_the_switch_under_process_isolation,
    grantee_replacement
);
cell_atomic!(lent_c2_a_write_grantees_replacement_is_refused_under_atomic_invocation, grantee_replacement);

// ---- C3 a direct call is unchanged -------------------------------------------------

async fn direct_unchanged(w: &W) {
    let l = world(w, true).await;
    put_code(w, &l.bt, &l.child(), &child_src("bob-v2"), "bob's replacement").await;
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "the parent is refused (the rule fires)");
    assert_eq!(
        body_of(&run(w, Some(&l.at), &l.child()).await),
        "bob-v2",
        "alice's own direct call runs the code she chose to call"
    );
    let carol = token(&uniq("carol"));
    assert_eq!(
        run(w, Some(&carol), &l.child()).await.status,
        StatusCode::FORBIDDEN,
        "exec=owner still refuses a stranger directly"
    );
}
cell!(lent_c3_a_direct_call_of_the_replaced_child_is_unchanged, direct_unchanged);

// ---- C4 what ends the refusal ---------------------------------------------------------

async fn resave_ends(w: &W) {
    let l = world(w, true).await;
    put_code(w, &l.bt, &l.child(), &child_src("bob-v2"), "bob").await;
    // The history lists superseded versions: alice's first is its only entry now.
    let (first_entry, _) = head_entry(w, &l.at, &l.child(), 0).await;
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "after bob");
    // (i) the same bytes, saved again by the owner.
    resave(w, &l.at, &l.child()).await;
    ran(&run(w, Some(&l.bt), &l.parent()).await, "bob-v2", "owner re-saved the bytes");

    // (ii) a re-deployment through POST /act/modules.
    share_write(w, &l.at, &l.child(), &l.bob).await;
    put_code(w, &l.bt, &l.child(), &child_src("bob-v3"), "bob again").await;
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "bob's second replacement re-arms it");
    w.must_deploy(&l.at, &l.child(), "kind=action&exec=owner", &child_src("alice-v3")).await;
    ran(&run(w, Some(&l.bt), &l.parent()).await, "alice-v3", "owner re-deployed");

    // (iii) a rollback to her own earlier version.
    share_write(w, &l.at, &l.child(), &l.bob).await;
    put_code(w, &l.bt, &l.child(), &child_src("bob-v4"), "bob a third time").await;
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "bob's third replacement");
    let r = w.req("POST", &format!("/act/{}/rollback", l.child()), Some(&l.at), Some(first_entry)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "rollback: {}", r.text);
    ran(&run(w, Some(&l.bt), &l.parent()).await, "alice-v1", "owner rolled back");
}
cell!(lent_c4_the_owners_own_code_write_ends_the_refusal, resave_ends);
cell_iso!(lent_c4_the_owners_own_code_write_ends_the_refusal_under_process_isolation, resave_ends);

// ---- C5 a policy or props write is not a re-save ------------------------------------

async fn not_a_resave(w: &W) {
    let l = world(w, true).await;
    put_code(w, &l.bt, &l.child(), &child_src("bob-v2"), "bob").await;
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "control: refused");
    let route = l.child();
    let g = w.req("GET", &format!("/act/{route}/policy"), Some(&l.at), None).await;
    let r = w.req("PUT", &format!("/act/{route}/policy"), Some(&l.at), Some(g.json)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "unchanged policy write: {}", r.text);
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "after alice's unchanged policy write");
    let props = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
    let r = w.req("PUT", &format!("/act/{route}/props"), Some(&l.at), Some(props)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "props write: {}", r.text);
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "after alice's props write");
    // The grantee cannot end it himself, with the same bytes or any others.
    put_code(w, &l.bt, &l.child(), &child_src("bob-v2"), "bob again").await;
    not_written_by_owner(&run(w, Some(&l.at), &l.parent()).await, "after bob re-saved his own bytes");
}
cell!(lent_c5_a_policy_or_props_write_does_not_end_the_refusal, not_a_resave);

// ---- C6 a delegated write ------------------------------------------------------------

async fn delegated_write(w: &W) {
    let l = world(w, false).await;
    ran(&run(w, Some(&l.bt), &l.parent()).await, "alice-v1", "control");
    let (g, dt) = w.grant(&l.at, &l.bob, false).await;
    put_code(w, &dt, &l.child(), &child_src("agent-v2"), "the agent writes under alice's grant").await;
    assert_eq!(body_of(&run(w, Some(&l.at), &l.child()).await), "agent-v2", "control: a direct run takes the new code");
    written_under_delegation(&run(w, Some(&l.bt), &l.parent()).await, "grant live");
    // A delegated re-save is not the owner's own write.
    let cur = w.req("GET", &format!("/act/{}/code", l.child()), Some(&l.at), None).await;
    put_code(w, &dt, &l.child(), &cur.text, "delegated re-save").await;
    written_under_delegation(&run(w, Some(&l.bt), &l.parent()).await, "after a delegated re-save");
    w.kill(&l.at, &g).await;
    written_under_delegation(&run(w, Some(&l.bt), &l.parent()).await, "grant revoked: still refused");
    resave(w, &l.at, &l.child()).await;
    ran(&run(w, Some(&l.bt), &l.parent()).await, "agent-v2", "alice re-saved with her own bearer");
    assert_eq!(marker(w, &l).await, "agent-v2");
}
cell!(lent_c6_a_delegated_write_is_refused_until_the_owner_resaves, delegated_write);
cell_iso!(lent_c6_a_delegated_write_is_refused_until_the_owner_resaves_under_process_isolation, delegated_write);

// ---- C7 a delegated deploy and rollback --------------------------------------------------

async fn delegated_deploy_and_rollback(w: &W) {
    let l = world(w, false).await;
    let (_g, dt) = w.grant(&l.at, &l.bob, false).await;
    // The agent creates a new helper under alice's name; her parent composes it.
    let (np, nc) = (uniq("lp"), uniq("lc"));
    w.obj(&l.at, &np).await;
    w.obj(&l.at, &nc).await;
    w.must_deploy(
        &l.at,
        &format!("{np}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={nc}:run"),
        &pass_src(&format!("{nc}:run")),
    )
    .await;
    w.must_deploy(&dt, &format!("{nc}:run"), "kind=action&exec=owner", &child_src("agent-new")).await;
    written_under_delegation(&run(w, None, &format!("{np}:run")).await, "a helper the agent deployed");
    resave(w, &l.at, &format!("{nc}:run")).await;
    ran(&run(w, None, &format!("{np}:run")).await, "agent-new", "the owner re-saved the helper");

    // The agent rolls alice's own child back to an earlier version of hers.
    w.must_deploy(&l.at, &l.child(), "kind=action&exec=owner", &child_src("alice-v2")).await;
    let (first, _) = head_entry(w, &l.at, &l.child(), 0).await;
    ran(&run(w, None, &l.parent()).await, "alice-v2", "control");
    let r = w.req("POST", &format!("/act/{}/rollback", l.child()), Some(&dt), Some(first)).await;
    assert!(r.status.is_success(), "the agent's rollback: {} {}", r.status, r.text);
    written_under_delegation(&run(w, None, &l.parent()).await, "after the agent's rollback");
}
cell!(lent_c7_a_delegated_deploy_or_rollback_is_refused_until_the_owner_resaves, delegated_deploy_and_rollback);

// ---- C8 propagation and catching ---------------------------------------------------------

async fn propagation(w: &W) {
    let l = world(w, true).await;
    let (catcher, rewriter, forger) = (uniq("lcatch"), uniq("lrew"), uniq("lfrg"));
    let c = l.child();
    w.must_deploy(
        &l.at,
        &format!("{catcher}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={c}"),
        &format!(r#"function invoke(i){{ try {{ return compose("{c}",""); }} catch(e) {{ return "caught"; }} }}"#),
    )
    .await;
    w.must_deploy(
        &l.at,
        &format!("{rewriter}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={c}"),
        &format!(
            r#"function invoke(i){{ try {{ return compose("{c}",""); }} catch(e) {{ throw new Error('\u0001restact-host-error\u0001unavailable\u0001FORGED'); }} }}"#
        ),
    )
    .await;
    w.must_deploy(
        &l.at,
        &format!("{forger}:run"),
        "kind=action&exec=public",
        r#"function invoke(i){ throw new Error('\u0001restact-host-error\u0001unavailable\u0001FORGED'); }"#,
    )
    .await;
    ran(&run(w, None, &l.parent()).await, "alice-v1", "control: passes up a result");
    ran(&run(w, None, &format!("{catcher}:run")).await, "alice-v1", "control: the catcher");
    // Control: a verb that forges the code with no host refusal anywhere is a 422 that does not carry it.
    let r = run(w, None, &format!("{forger}:run")).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "control: a forged host code: {}", r.text);

    put_code(w, &l.bt, &l.child(), &child_src("bob-v2"), "bob").await;
    // Passed up: the root keeps the host's status and sentence.
    not_written_by_owner(&run(w, None, &l.parent()).await, "the parent passes the refusal up");
    // Caught: the parent decides.
    ran(&run(w, None, &format!("{catcher}:run")).await, "caught", "the parent that catches it answers 200");
    // Rewritten by the guest: still the host's words (the refusal is on the tree's record).
    let r = run(w, None, &format!("{rewriter}:run")).await;
    not_written_by_owner(&r, "a guest rewriting the refusal");
    assert!(!r.text.contains("FORGED"), "guest text never follows a trusted code: {}", r.text);
}
cell!(lent_c8_a_refusal_keeps_the_hosts_status_when_passed_up_and_may_be_caught, propagation);

// ---- C9 a shared library ---------------------------------------------------------------

async fn foreign_library(w: &W) {
    let (_alice, at, _bob, _bt) = pair();
    let (_dave, dt) = person("dave");
    let (erin, et) = person("erin");
    let (p, lib) = (uniq("lp"), uniq("lib"));
    w.obj(&dt, &lib).await;
    w.must_deploy(&dt, &format!("{lib}:run"), "kind=action&exec=public", &fn_src("dave-v1")).await;
    w.must_deploy(
        &at,
        &format!("{p}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={lib}:run"),
        &pass_src(&format!("{lib}:run")),
    )
    .await;
    ran(
        &run(w, None, &format!("{p}:run")).await,
        "dave-v1",
        "control: a library its owner wrote runs under alice's switch",
    );
    share_write(w, &dt, &format!("{lib}:run"), &erin).await;
    put_code(w, &et, &format!("{lib}:run"), &fn_src("erin-v2"), "erin").await;
    not_written_by_owner(&run(w, None, &format!("{p}:run")).await, "erin's replacement of dave's library");
    resave(w, &dt, &format!("{lib}:run")).await;
    ran(&run(w, None, &format!("{p}:run")).await, "erin-v2", "dave re-saved");
}
cell!(lent_c9_a_shared_library_runs_when_its_own_owner_wrote_it, foreign_library);

// ---- C10 a switching child is exempt, its own children are not --------------------------------

async fn switching_child(w: &W) {
    let (_alice, at, _bob, _bt) = pair();
    let (_dave, dt) = person("dave");
    let (erin, et) = person("erin");
    let (p, own, leaf) = (uniq("lp"), uniq("lown"), uniq("lleaf"));
    w.obj(&dt, &leaf).await;
    w.must_deploy(&dt, &format!("{leaf}:run"), "kind=action&exec=public", &fn_src("leaf-ok")).await;
    share_write(w, &dt, &format!("{leaf}:run"), &erin).await;
    w.must_deploy(
        &dt,
        &format!("{own}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={leaf}:run"),
        &format!(r#"function invoke(i){{ try {{ return "own-ran:" + compose("{leaf}:run",""); }} catch(e) {{ return "own-ran:leaf-refused"; }} }}"#),
    )
    .await;
    w.must_deploy(
        &at,
        &format!("{p}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={own}:run"),
        &pass_src(&format!("{own}:run")),
    )
    .await;
    ran(&run(w, None, &format!("{p}:run")).await, "own-ran:leaf-ok", "control: everything runs");
    put_code(w, &et, &format!("{leaf}:run"), &fn_src("erin-leaf"), "erin replaces the leaf").await;
    let r = run(w, None, &format!("{p}:run")).await;
    ran(&r, "own-ran:leaf-refused", "the switching child runs (exempt); its leaf is checked against dave's own switch");
}
cell!(lent_c10_a_switching_child_is_exempt_and_lends_to_its_own_children, switching_child);

// ---- C11 nesting ---------------------------------------------------------------------

async fn nesting(w: &W) {
    let (_alice, at, _bob, _bt) = pair();
    let (_dave, dt) = person("dave");
    let (erin, et) = person("erin");
    let (r, l, m) = (uniq("lr"), uniq("ll"), uniq("lm"));
    w.obj(&dt, &m).await;
    w.obj(&dt, &l).await;
    w.must_deploy(&dt, &format!("{m}:run"), "kind=action&exec=public", &fn_src("m-v1")).await;
    share_write(w, &dt, &format!("{m}:run"), &erin).await;
    w.must_deploy(
        &dt,
        &format!("{l}:run"),
        &format!("kind=action&exec=public&calls={m}:run"),
        &pass_src(&format!("{m}:run")),
    )
    .await;
    w.must_deploy(
        &at,
        &format!("{r}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={l}:run"),
        &pass_src(&format!("{l}:run")),
    )
    .await;
    ran(&run(w, None, &format!("{r}:run")).await, "m-v1", "control");
    put_code(w, &et, &format!("{m}:run"), &fn_src("m-erin"), "erin").await;
    not_written_by_owner(&run(w, None, &format!("{r}:run")).await, "two hops below the switch");
    resave(w, &dt, &format!("{m}:run")).await;
    ran(&run(w, None, &format!("{r}:run")).await, "m-erin", "dave re-saved the inner child");
}
cell!(lent_c11_lending_persists_through_nested_frames, nesting);

// ---- C12 a switch to the anonymous principal lends nothing ------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn lent_c12_a_switch_to_the_anonymous_principal_lends_nothing() {
    for b in bk() {
        if !have_runner() {
            return;
        }
        let store = b.store.clone();
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        let w = W::from(finish(st, &store), store, None);
        let open = |m: &'static str, uri: String, body: String| {
            let w = &w;
            async move {
                let rq = Request::builder()
                    .method(m)
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "text/javascript")
                    .body(Body::from(body))
                    .expect("request");
                let resp = crate::grants::test_router(&w.st).oneshot(rq).await.expect("response");
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                (status, String::from_utf8_lossy(&bytes).to_string())
            }
        };
        let (p, c) = (uniq("lp"), uniq("lc"));
        for (route, extra, src) in [
            (format!("{c}:run"), "kind=action&exec=public".to_string(), child_src("v1")),
            (
                format!("{p}:run"),
                format!("kind=action&runs_as=owner&exec=public&calls={c}:run"),
                pass_src(&format!("{c}:run")),
            ),
        ] {
            let (s, t) =
                open("POST", format!("/act/modules?verb={route}&lang=text/javascript&wall_ms=30000&{extra}"), src)
                    .await;
            assert_eq!(s, StatusCode::CREATED, "deploy {route}: {t}");
        }
        let (s, t) = open("PUT", format!("/act/{c}:run/code"), child_src("v2")).await;
        assert!(s.is_success(), "replace: {s} {t}");
        let (s, t) = open("POST", format!("/act/{p}:run"), "{}".to_string()).await;
        assert_eq!(s, StatusCode::OK, "an open host has no one to lend to: {t}");
        assert!(t.contains("v2"), "{t}");
    }
}

// ---- C13 an unrecorded writer is refused ------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn lent_c13_a_child_with_no_recorded_writer_is_refused() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let l = world(&w, false).await;
        ran(&run(&w, None, &l.parent()).await, "alice-v1", "control");
        // The shape of a seeded record: nothing records who wrote its code (ADR-0191, ADR-0193).
        let mut rec =
            w.store.deployments().expect("records").into_iter().find(|r| r.route == l.child()).expect("child record");
        rec.code_written_by = None;
        w.store.put_deployment(&rec).expect("put");
        let w2 = w.reload();
        not_written_by_owner(&run(&w2, None, &l.parent()).await, "a record with no code writer (fail closed)");
    }
}

// ---- C14 (b) a native that runs as its owner is a switch point ----------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn lent_c14b_a_native_that_runs_as_its_owner_lends_to_what_it_composes() {
    for b in bk() {
        if !have_runner() {
            return;
        }
        let (alice, at) = person("lnat");
        let (bob, bt) = person("lnbob");
        let child = uniq("lnc");
        let child_route = format!("{child}:run");
        let store = b.store.clone();
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let handler_target = child_route.clone();
        let handler: crate::wasm_exec::NativeHandler = Arc::new(move |ctx: &mut crate::wasm_exec::NativeCtx| {
            let out = match ctx.compose(&handler_target, Vec::new()) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                Err(e) => format!("{}|{}", e.code, e.message),
            };
            Ok(out.into_bytes())
        });
        let mut spec = crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Action,
            crate::policy::Policy {
                owner: alice.clone(),
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Public],
                write: vec![crate::policy::Subject::Owner],
            },
        );
        spec.runs_as_owner = true;
        spec.granted_compose = true;
        spec.allowed_calls.insert(child_route.clone());
        exec.register_native_verb("lnat/{id}:nat", spec, handler);
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let w = W::from(finish(st, &store), store, None);
        w.obj(&at, &child).await;
        w.must_deploy(&at, &child_route, "kind=action&exec=owner", &fn_src("alice-v1")).await;
        share_write(&w, &at, &child_route, &bob).await;
        let carol = token(&uniq("carol"));
        let call = |tok: String| {
            let w = &w;
            async move { run(w, Some(&tok), "lnat/1:nat").await }
        };
        let r = call(carol.clone()).await;
        assert!(
            r.status == StatusCode::OK && r.text.contains("alice-v1"),
            "control: the native composes alice's child under her authority: {} {}",
            r.status,
            r.text
        );
        put_code(&w, &bt, &child_route, &fn_src("bob-v2"), "bob").await;
        let r = call(carol.clone()).await;
        assert!(
            r.text.contains("unavailable|") && r.text.contains(D503),
            "the child under the native's switch is refused: {} {}",
            r.status,
            r.text
        );
        assert!(!r.text.contains("bob-v2"), "{}", r.text);
        resave(&w, &at, &child_route).await;
        let r = call(carol).await;
        assert!(r.text.contains("bob-v2"), "re-saved: {}", r.text);
    }
}

// ---- C15 accessor dispatch -----------------------------------------------------------------

async fn accessor(w: &W) {
    let (_alice, at, bob, bt) = pair();
    let (d, d2, cf) = (uniq("lacc"), uniq("lacc"), uniq("lcf"));
    w.obj(&at, &cf).await;
    w.must_deploy(&at, &format!("{cf}:run"), "kind=function&exec=owner", &fn_src("alice-v1")).await;
    share_write(w, &at, &format!("{cf}:run"), &bob).await;
    for (root, extra) in [(&d, "runs_as=owner&"), (&d2, "")] {
        w.must_deploy(
            &at,
            &format!("{root}/{{id}}:get"),
            &format!("kind=function&{extra}exec=public&calls={cf}:run"),
            &format!(r#"function invoke(i){{ return compose("{cf}:run",""); }}"#),
        )
        .await;
        let r = w.req("PUT", &format!("/act/{root}/1"), Some(&at), Some(json!({"v": "1"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    }
    let get = |root: &String| {
        let at = at.clone();
        let root = root.clone();
        async move { w.req("GET", &format!("/act/{root}/1"), Some(&at), None).await }
    };
    assert!(get(&d).await.text.contains("alice-v1"), "control: the switching accessor");
    put_code(w, &bt, &format!("{cf}:run"), &fn_src("bob-v2"), "bob").await;
    let r = get(&d2).await;
    assert!(
        r.status == StatusCode::OK && r.text.contains("bob-v2"),
        "a caller-run accessor is not lent: {} {}",
        r.status,
        r.text
    );
    let r = get(&d).await;
    not_written_by_owner(&r, "the data-plane GET through a runs_as=owner accessor");
    resave(w, &at, &format!("{cf}:run")).await;
    let r = get(&d).await;
    assert!(r.status == StatusCode::OK && r.text.contains("bob-v2"), "re-saved: {} {}", r.status, r.text);
}
cell!(lent_c15_accessor_dispatch_under_runs_as_owner, accessor);
cell_iso!(lent_c15_accessor_dispatch_under_runs_as_owner_under_process_isolation, accessor);

// ---- C16 lifecycle hooks -----------------------------------------------------------------------

async fn hooks(w: &W) {
    let l = world(w, true).await;
    let (h, m, mk) = (uniq("lhk"), uniq("lhm"), uniq("lmk"));
    w.obj(&l.at, &m).await;
    let c = l.child();
    let hook = format!(
        r#"function invoke(i){{ var r; try {{ r = compose("{c}",""); }} catch(e) {{ r = "refused"; }} obj.setAt("{m}","r",r); return "ok"; }}"#
    );
    w.must_deploy(&l.at, &format!("{h}/{{id}}:onCreate"), &format!("kind=action&calls={c}"), &hook).await;
    // A verb of alice's that creates an object in the hooked collection from inside its own frame.
    w.must_deploy(
        &l.at,
        &format!("{mk}:go"),
        "kind=action&runs_as=owner&exec=public",
        &format!(r#"function invoke(i){{ obj.setAt("{h}/3","v","1"); return "ok"; }}"#),
    )
    .await;
    let put = |n: u32| {
        let at = l.at.clone();
        let h = h.clone();
        async move {
            let r = w.req("PUT", &format!("/act/{h}/{n}"), Some(&at), Some(json!({"v": "1"}))).await;
            assert_eq!(
                r.status,
                StatusCode::CREATED,
                "create {h}/{n} is not blocked by the hook's refusal: {}",
                r.text
            );
        }
    };
    put(1).await;
    assert_eq!(w.text(&l.at, &m, "r").await, "alice-v1", "control: the hook composes alice's child");
    put_code(w, &l.bt, &c, &child_src("bob-v2"), "bob").await;
    put(2).await;
    assert_eq!(
        w.text(&l.at, &m, "r").await,
        "refused",
        "the hook's composed child is refused under the hook owner's authority"
    );
    let r = w.req("POST", &format!("/act/{mk}:go"), Some(&l.at), Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(w.text(&l.at, &m, "r").await, "refused", "the same through a write made by a runs_as=owner verb");
    resave(w, &l.at, &c).await;
    put(4).await;
    assert_eq!(w.text(&l.at, &m, "r").await, "bob-v2", "re-saved: the hook composes it again");
}
cell!(lent_c16_lifecycle_hook_children_are_lent, hooks);
cell_iso!(lent_c16_lifecycle_hook_children_are_lent_under_process_isolation, hooks);
cell_atomic!(lent_c16_lifecycle_hook_children_are_lent_under_atomic_invocation, hooks);

/// A hook written under a live grant still fires (its root is governed by the elevated-code stamp,
/// not by this rule) and its owner-written child runs.
async fn delegated_hook_control(w: &W) {
    let l = world(w, false).await;
    let (h, m) = (uniq("lhk"), uniq("lhm"));
    w.obj(&l.at, &m).await;
    let (_g, dt) = w.grant(&l.at, &l.bob, false).await;
    let c = l.child();
    let hook = format!(r#"function invoke(i){{ obj.setAt("{m}","r",compose("{c}","")); return "ok"; }}"#);
    w.must_deploy(&dt, &format!("{h}/{{id}}:onCreate"), &format!("kind=action&calls={c}"), &hook).await;
    let r = w.req("PUT", &format!("/act/{h}/1"), Some(&l.at), Some(json!({"v": "1"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(
        w.text(&l.at, &m, "r").await,
        "alice-v1",
        "a delegated hook root fires and its owner-written child runs"
    );
}
cell!(lent_c16b_a_delegated_hook_root_is_not_checked_only_its_children, delegated_hook_control);

// ---- C17 schedule and subscription firings --------------------------------------------------------

fn job_src(label: &str) -> String {
    format!(
        r#"function invoke(i){{ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.set("v","{label}"); return "{label}"; }}"#
    )
}

async fn record(w: &W, kind: &str, id: &str, tok: &str) -> Value {
    let r = w.req("GET", &format!("/act/{kind}/{id}"), Some(tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "{kind} {id}: {}", r.text);
    r.json
}

async fn firings(w: &W) {
    let (_alice, at, bob, bt) = pair();
    // Schedule on a caller-run target a write grantee can replace.
    let j = uniq("ljob");
    w.obj(&at, &j).await;
    w.must_deploy(&at, &format!("{j}:run"), "kind=action&exec=owner", &job_src("alice-v1")).await;
    share_write(w, &at, &format!("{j}:run"), &bob).await;
    let sid = w.schedule(&at, &format!("{j}:run")).await;
    w.sweep().await;
    assert_eq!(w.num(&at, &j, "n").await, 1, "control: the schedule fires");
    assert_eq!(record(w, "schedules", &sid, &at).await["lastOutcome"], "ok", "control");
    put_code(w, &bt, &format!("{j}:run"), &job_src("bob-v2"), "bob").await;
    w.sweep().await;
    assert_eq!(w.num(&at, &j, "n").await, 1, "the replaced target did not run");
    let rec = record(w, "schedules", &sid, &at).await;
    assert_eq!(rec["lastOutcome"], "error", "{rec}");
    assert_eq!(rec["lastError"]["code"], "unavailable", "{rec}");
    resave(w, &at, &format!("{j}:run")).await;
    w.sweep().await;
    assert_eq!(w.num(&at, &j, "n").await, 2, "re-saved: it fires");
    assert_eq!(record(w, "schedules", &sid, &at).await["lastOutcome"], "ok");

    // Subscription: bob replaces the target, then publishes.
    let (j2, topic) = (uniq("ljob"), uniq("ltopic"));
    w.obj(&at, &j2).await;
    w.obj(&at, &topic).await;
    w.must_deploy(&at, &format!("{j2}:run"), "kind=action&exec=owner", &job_src("alice-v1")).await;
    share_write(w, &at, &format!("{j2}:run"), &bob).await;
    let rid = w.subscription(&at, &topic, &format!("{j2}:run")).await;
    w.deliver(&topic).await;
    assert_eq!(w.num(&at, &j2, "n").await, 1, "control: the subscription fires");
    put_code(w, &bt, &format!("{j2}:run"), &job_src("bob-v2"), "bob").await;
    w.deliver(&topic).await;
    assert_eq!(w.num(&at, &j2, "n").await, 1, "the replaced target did not run for the publish");
    let rec = record(w, "subscriptions", &rid, &at).await;
    assert_eq!(rec["lastOutcome"], "error", "{rec}");
    assert_eq!(rec["lastError"]["code"], "unavailable", "{rec}");

    // A delegated write of the target: the firing is skipped as delegation-bound.
    let j3 = uniq("ljob");
    let (_g, dt) = w.grant(&at, &bob, false).await;
    w.obj(&at, &j3).await;
    w.must_deploy(&at, &format!("{j3}:run"), "kind=action&exec=owner", &job_src("alice-v1")).await;
    let s3 = w.schedule(&at, &format!("{j3}:run")).await;
    w.sweep().await;
    assert_eq!(w.num(&at, &j3, "n").await, 1, "control");
    put_code(w, &dt, &format!("{j3}:run"), &job_src("agent-v2"), "the agent").await;
    w.sweep().await;
    assert_eq!(w.num(&at, &j3, "n").await, 1, "the delegated target did not run");
    assert_eq!(record(w, "schedules", &s3, &at).await["lastOutcome"], "skipped");

    // A target that runs as its owner is a switch point: exempt, whoever wrote it.
    let (_dave, dtok) = person("dave");
    let j4 = uniq("ljob");
    w.obj(&dtok, &j4).await;
    w.must_deploy(&dtok, &format!("{j4}:run"), "kind=action&runs_as=owner&exec=public", &job_src("dave")).await;
    let s4 = w.schedule(&at, &format!("{j4}:run")).await;
    w.sweep().await;
    assert_eq!(record(w, "schedules", &s4, &at).await["lastOutcome"], "ok", "a switching target is exempt");
}
cell!(lent_c17_registration_firings_run_only_owner_written_targets, firings);
cell_iso!(lent_c17_registration_firings_run_only_owner_written_targets_under_process_isolation, firings);

/// A schedule made while the target carried no stamp has no recorded grant, so only the switch's own refusal can
/// stop it once an agent's code write stamps the target and the grant ends: that refusal reads as `skipped` in
/// process and under isolation alike.
async fn firing_root_switch_refusal(w: &W) {
    let (_alice, at, bob, bt) = pair();
    let j = uniq("ljob");
    let route = format!("{j}:run");
    w.obj(&at, &j).await;
    w.must_deploy(&at, &route, "kind=action&runs_as=owner&exec=public", &job_src("alice-v1")).await;
    let sid = w.schedule(&bt, &route).await;
    w.sweep().await;
    assert_eq!(w.num(&at, &j, "n").await, 1, "control: the firing runs the switching target");
    assert_eq!(record(w, "schedules", &sid, &bt).await["lastOutcome"], "ok", "control");
    let (g, dt) = w.grant(&at, &bob, false).await;
    put_code(w, &dt, &route, &job_src("agent-v2"), "the agent writes the switching target").await;
    assert_eq!(w.bound_via(&at, &route).await.as_deref(), Some(bob.as_str()), "control: the agent's write stamped it");
    w.kill(&at, &g).await;
    w.sweep().await;
    assert_eq!(w.num(&at, &j, "n").await, 1, "the target did not run once its grant ended");
    assert_eq!(
        record(w, "schedules", &sid, &bt).await["lastOutcome"],
        "skipped",
        "the switch's refusal at a firing root is a skip"
    );
}
cell!(lent_p3_a_firing_roots_switch_refusal_is_skipped, firing_root_switch_refusal);
cell_iso!(lent_p3_a_firing_roots_switch_refusal_is_skipped_under_process_isolation, firing_root_switch_refusal);

// ---- P5 a switching child written by an agent keeps the stamp rule's own refusal ----------------------

async fn switching_child_stamp_rule(w: &W) {
    let (_alice, at, bob, _bt) = pair();
    let (_dave, dt) = person("dave");
    let (p, dc) = (uniq("lp"), uniq("ldc"));
    let child = format!("{dc}:run");
    w.obj(&dt, &dc).await;
    let (g, agent) = w.grant(&dt, &bob, false).await;
    w.must_deploy(&agent, &child, "kind=action&runs_as=owner&exec=public", &fn_src("dave-agent")).await;
    w.must_deploy(
        &at,
        &format!("{p}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={child}"),
        &pass_src(&child),
    )
    .await;
    ran(
        &run(w, None, &format!("{p}:run")).await,
        "dave-agent",
        "the switching child runs while the grant is live (exempt from the lent rule)",
    );
    w.kill(&dt, &g).await;
    let r = run(w, None, &format!("{p}:run")).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    assert_eq!(code(&r), "delegation-bound", "{}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("installed under a delegation"), "the stamp rule's sentence: {}", r.text);
    assert_ne!(detail, D403, "not the lent rule's sentence: {}", r.text);
}
cell!(lent_p5_a_switching_child_an_agent_wrote_answers_with_the_stamp_rule, switching_child_stamp_rule);

// ---- P4 what the record cannot prove fails closed ---------------------------------------------------------------

/// The child's stored record as JSON, edited and written back.
fn edit_record(w: &W, route: &str, f: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let rec = w.store.deployments().expect("records").into_iter().find(|r| r.route == route).expect("record");
    let mut v = serde_json::to_value(&rec).expect("json");
    f(v.as_object_mut().expect("object"));
    let back: crate::store::DeploymentRecord = serde_json::from_value(v).expect("deserialize");
    w.store.put_deployment(&back).expect("put");
}

#[tokio::test(flavor = "multi_thread")]
async fn lent_p4_a_record_naming_the_owner_but_neither_mark_is_not_owner_written() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let l = world(&w, false).await;
        ran(&run(&w, None, &l.parent()).await, "alice-v1", "control");
        // A record from before the marks existed: the owner is the writer and nothing else says how.
        edit_record(&w, &l.child(), |m| {
            let owner = m["owner"].clone();
            m.insert("code_written_by".to_string(), owner);
            m.remove("code_full_authority");
            m.remove("code_written_delegated");
        });
        not_written_by_owner(
            &run(&w.reload(), None, &l.parent()).await,
            "an unmarked record (fail closed to 503, not a delegation claim)",
        );
        // Only the explicit mark answers 403.
        edit_record(&w, &l.child(), |m| {
            m.insert("code_written_delegated".to_string(), json!(true));
        });
        written_under_delegation(
            &run(&w.reload(), None, &l.parent()).await,
            "the owner's delegated write, recorded as such",
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lent_p4_a_reown_is_refused_for_reach_then_for_the_writer_until_the_new_owner_saves() {
    for b in bk() {
        if !have_runner() {
            return;
        }
        let op = uniq("op");
        let w = reown_world(&b.store, &op);
        let (alice, at, bob, bt) = pair();
        let (p, c) = (uniq("lp"), uniq("lc"));
        let (parent, child) = (format!("{p}:run"), format!("{c}:run"));
        w.obj(&at, &p).await;
        w.obj(&at, &c).await;
        w.must_deploy(&at, &child, "kind=action&exec=public", &fn_src("alice-v1")).await;
        w.must_deploy(&at, &parent, &format!("kind=action&runs_as=owner&exec=public&calls={child}"), &pass_src(&child))
            .await;
        share_write(&w, &at, &child, &bob).await;
        ran(&run(&w, None, &parent).await, "alice-v1", "control");
        put_code(&w, &bt, &child, &fn_src("bob-v2"), "bob").await;
        not_written_by_owner(&run(&w, None, &parent).await, "bob's replacement");
        let r =
            w.req("POST", "/admin/reown", Some(&token(&op)), Some(json!({"from": alice, "to": bob, "path": c}))).await;
        assert_eq!(r.status, StatusCode::OK, "reown: {}", r.text);
        // The reown moved the verb to an owner the lender never chose, which is decided before who wrote the code (ADR-0197).
        let reach =
            |r: Resp, what: &str| refused(&r, StatusCode::SERVICE_UNAVAILABLE, "unavailable", reach::REACH, what);
        reach(run(&w, None, &parent).await, "the verb now belongs to an owner the lender did not choose");
        // Once the lender pins the new owner only the writer check is left, and a reown must not have made the code owner-written.
        resave(&w, &at, &parent).await;
        not_written_by_owner(&run(&w, None, &parent).await, "the reown does not make bob's earlier code owner-written");
        put_code(&w, &bt, &child, &fn_src("bob-v3"), "the new owner re-saves").await;
        ran(&run(&w, None, &parent).await, "bob-v3", "the new owner's own write ends it");
    }
}

// ---- the record --------------------------------------------------------------------------------

/// The two marks the child's stored record carries: (full authority, written under a delegation).
fn marks(w: &W, route: &str) -> (bool, bool) {
    let rec = w.store.deployments().expect("records").into_iter().find(|r| r.route == route).expect("record");
    let v = serde_json::to_value(&rec).expect("json");
    (v["code_full_authority"].as_bool().unwrap_or(false), v["code_written_delegated"].as_bool().unwrap_or(false))
}

async fn record_member(w: &W) {
    let l = world(w, true).await;
    let c = l.child();
    assert_eq!(marks(w, &c), (true, false), "a deployment by the owner's own credential records full authority");
    put_code(w, &l.bt, &c, &child_src("bob-v2"), "bob").await;
    assert_eq!(marks(w, &c), (false, false), "another principal's code write clears both");
    let g = w.req("GET", &format!("/act/{c}/policy"), Some(&l.at), None).await;
    w.req("PUT", &format!("/act/{c}/policy"), Some(&l.at), Some(g.json)).await;
    assert_eq!(marks(w, &c), (false, false), "a policy write carries them");
    resave(w, &l.at, &c).await;
    assert_eq!(marks(w, &c), (true, false), "the owner's re-save sets full authority");
    let (_g, dt) = w.grant(&l.at, &l.bob, false).await;
    put_code(w, &dt, &c, &child_src("agent"), "agent").await;
    assert_eq!(marks(w, &c), (false, true), "a delegated write by the owner's subject records the delegation");
    let g = w.req("GET", &format!("/act/{c}/policy"), Some(&l.at), None).await;
    w.req("PUT", &format!("/act/{c}/policy"), Some(&l.at), Some(g.json)).await;
    assert_eq!(marks(w, &c), (false, true), "a policy write carries the delegation mark");
}
cell!(lent_record_marks_follow_the_credential_of_each_code_write, record_member);

/// The marks live in the stored record, so they survive the store's own serialization (Mem, Fs, and PostgreSQL
/// when it is configured), and a record written without them reads as neither.
async fn marks_round_trip(w: &W) {
    let l = world(w, false).await;
    let c = l.child();
    edit_record(w, &c, |m| {
        m.insert("code_full_authority".to_string(), json!(true));
        m.insert("code_written_delegated".to_string(), json!(true));
    });
    assert_eq!(marks(w, &c), (true, true), "both marks come back from the store");
    edit_record(w, &c, |m| {
        m.remove("code_full_authority");
        m.remove("code_written_delegated");
    });
    assert_eq!(marks(w, &c), (false, false), "absent marks read false");
}
cell!(lent_record_marks_round_trip_through_the_store, marks_round_trip);

/// A firing or a request is told apart on the thread that starts the invoke, and the flag never outlives it.
#[test]
fn lent_p1_the_firing_flag_is_scoped_to_one_invoke_and_restored_on_a_panic() {
    use crate::delegation::{in_firing, with_firing};
    assert!(!in_firing(), "a thread starts outside a firing");
    with_firing(true, || {
        assert!(in_firing(), "inside the firing");
        assert!(!with_firing(false, in_firing), "an invoke that is not a firing clears it");
        assert!(in_firing(), "and the firing is restored after it");
    });
    assert!(!in_firing(), "a direct call on the same thread after a firing is a request");
    let panicked = std::panic::catch_unwind(|| with_firing(true, || panic!("boom")));
    assert!(panicked.is_err());
    assert!(!in_firing(), "an unwinding firing restores the flag");
}

// restactd#2156: lent authority reaches only owners its lender chose (child module).
#[path = "lent_reach_tests.rs"]
mod reach;
