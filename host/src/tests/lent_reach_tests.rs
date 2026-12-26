//! restactd#2156: lent authority reaches only the owners its lender chose. In a frame that runs with an
//! authority its request did not bring (below a runs_as=owner switch, below a lifecycle hook's root, in a
//! schedule or subscription firing), a callee that neither switches itself nor is native runs only when its
//! owner is the lender or the owner the calling verb's own record pinned for the exact edge that admitted the
//! call (a registration pins its target's owner at create). Any other callee is refused 503 unavailable with
//! one fixed detail and no Retry-After, before ADR-0196's writer check.
//! Child of the lent module, reusing its world. Every test name is lent_reach_...:
//! cargo test -p restactd --lib delegation_stamp_tests::lent::reach::
//!
//! Every cell asserts a control (the owner's own callee runs, a pinned or exempt callee runs) BEFORE the step
//! the rule changes, so a red run names the missing refusal and not a broken harness. Observation is over HTTP,
//! the two registration sweep seams and the stored record's JSON (call_owners), never a Rust field.
//! Cells ending in _under_process_isolation run a worker process; _under_atomic_invocation the atomic executor.

use super::*;

pub(super) const REACH: &str = "a verb in this request would run with lent authority, but the verb it reaches belongs to another principal that neither lends this authority nor was chosen by the calling verb's owner; this lasts until that owner chooses it or the route stops reaching it";

fn reach_refused(r: &Resp, what: &str) {
    refused(r, StatusCode::SERVICE_UNAVAILABLE, "unavailable", REACH, what);
}

/// The calling verb: composes the route its input names, so the caller of a lent verb steers the target.
fn move_src() -> String {
    r#"function invoke(i){ return compose(JSON.parse(i).dest+":accept",""); }"#.to_string()
}

/// A caller-run attacker verb: reads an owner-only object of the lender and says what it saw.
fn exploit_src(sec: &str) -> String {
    format!(
        r#"function invoke(i){{ var s="none"; try {{ s = obj.getAt("{sec}","k"); }} catch(e){{ s="denied"; }} if (!s) {{ s="denied"; }} try {{ obj.set("ran","mal"); }} catch(e){{}} return "mal-ran:"+s; }}"#
    )
}

/// A job that counts its runs and names its author on a marker object the lender owns.
fn tick_src(mk: &str, label: &str) -> String {
    format!(
        r#"function invoke(i){{ var n=Number(obj.getAt("{mk}","n")||"0")+1; obj.setAt("{mk}","n",String(n)); obj.setAt("{mk}","v","{label}"); return "{label}"; }}"#
    )
}

/// Composes one fixed route and stores what came back, or "refused", on its own bound object.
fn store_src(target: &str) -> String {
    format!(
        r#"function invoke(i){{ var r; try {{ r = compose("{target}",""); }} catch(e){{ r="refused"; }} obj.set("r", r); return r; }}"#
    )
}

async fn mv(w: &W, tok: &str, route: &str, dest: &str) -> Resp {
    w.req("POST", &format!("/act/{route}"), Some(tok), Some(json!({ "dest": dest }))).await
}

async fn drop_verb(w: &W, tok: &str, route: &str) {
    let r = w.req("DELETE", &format!("/act/{route}/code"), Some(tok), None).await;
    assert!(r.status.is_success(), "remove {route}: {} {}", r.status, r.text);
}

/// A child object of someone else's object, created by tok.
async fn child_obj(w: &W, tok: &str, path: &str) {
    let r = w.req("PUT", &format!("/act/{path}"), Some(tok), Some(json!({"seed": "1"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup {path}: {}", r.text);
}

fn one(k: &str, v: &str) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(k.to_string(), json!(v));
    Value::Object(m)
}

/// The edge-to-owner record the calling verb's stored record carries (empty when it names none).
fn pins(w: &W, route: &str) -> Value {
    let rec = w.store.deployments().expect("records").into_iter().find(|r| r.route == route).expect("record");
    let v = serde_json::to_value(&rec).expect("json");
    v.get("call_owners").cloned().unwrap_or_else(|| json!({}))
}

struct S {
    at: String,
    mt: String,
    /// alice's object holding the runs_as=owner mover.
    al: String,
    /// alice's destination with her own caller-run accept.
    ad: String,
    /// mallory's destination with her caller-run accept.
    md: String,
    /// alice's owner-only object and the value in it.
    sec: String,
    secret: String,
}

/// alice's runs_as=owner mover (calls *:accept, exec public), alice's own accept, mallory's accept over her own
/// object and alice's owner-only secret.
async fn reach_world(w: &W) -> S {
    let (_a, at) = person("ralice");
    let (_m, mt) = person("rmal");
    let (al, ad, md, sec) = (uniq("ral"), uniq("rad"), uniq("rmd"), uniq("rsec"));
    let secret = uniq("topsecret");
    w.obj(&at, &al).await;
    w.obj(&at, &ad).await;
    w.obj(&mt, &md).await;
    let r = w.req("PUT", &format!("/act/{sec}"), Some(&at), Some(json!({"seed": "1", "k": secret.clone(), "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup secret: {}", r.text);
    w.must_deploy(&at, &format!("{ad}:accept"), "kind=action&exec=public", &fn_src("alice-accept")).await;
    w.must_deploy(&at, &format!("{al}:move"), "kind=action&runs_as=owner&exec=public&calls=*:accept", &move_src())
        .await;
    w.must_deploy(&mt, &format!("{md}:accept"), "kind=action&exec=public", &exploit_src(&sec)).await;
    S { at, mt, al, ad, md, sec, secret }
}

// ---- S1 a pattern reaches another principal's verb -----------------------------------------------

/// Without the rule mallory's accept runs with alice's subject authority, reads her owner-only object and
/// the body carries it.
async fn s1(w: &W) {
    let x = reach_world(w).await;
    let mover = format!("{}:move", x.al);
    ran(&mv(w, &x.mt, &mover, &x.ad).await, "alice-accept", "control: alice's own caller-run accept via the pattern");
    // Control: the same attacker code deployed as runs_as=owner switches to mallory and cannot read alice's object.
    let md2 = uniq("rmd2");
    w.obj(&x.mt, &md2).await;
    w.must_deploy(&x.mt, &format!("{md2}:accept"), "kind=action&runs_as=owner&exec=public", &exploit_src(&x.sec)).await;
    let r = mv(w, &x.mt, &mover, &md2).await;
    ran(&r, "mal-ran:denied", "control: a switching target is exempt and runs as mallory");
    assert!(!r.text.contains(&x.secret), "control: a switched frame reads nothing of alice's: {}", r.text);
    let r = mv(w, &x.mt, &mover, &x.md).await;
    reach_refused(&r, "mallory's caller-run accept reached through alice's *:accept");
    assert!(
        !r.text.contains(&x.secret) && !r.text.contains("mal-ran"),
        "the body carries nothing of the attacker's run: {}",
        r.text
    );
    assert_eq!(w.text(&x.mt, &x.md, "ran").await, "", "the attacker's code left no marker");
    let r = mv(w, &x.mt, &mover, &x.ad).await;
    ran(&r, "alice-accept", "the refusal is per target: alice's own accept still runs");
}
cell!(lent_reach_s1_a_pattern_reaching_another_principals_verb_is_refused, s1);
cell_iso!(lent_reach_s1_a_pattern_reaching_another_principals_verb_is_refused_under_process_isolation, s1);
cell_atomic!(lent_reach_s1_a_pattern_reaching_another_principals_verb_is_refused_under_atomic_invocation, s1);

// ---- transitive ------------------------------------------------------------------------------------

/// R (runs_as=owner) reaches alice's caller-run C by an exact edge; C holds the pattern. Without the rule the
/// lent bit passes through C and mallory's accept runs.
async fn transitive(w: &W) {
    let x = reach_world(w).await;
    let (rr, cc) = (uniq("rr"), uniq("rc"));
    w.obj(&x.at, &rr).await;
    w.obj(&x.at, &cc).await;
    w.must_deploy(&x.at, &format!("{cc}:run"), "kind=action&exec=public&calls=*:accept", &move_src()).await;
    w.must_deploy(
        &x.at,
        &format!("{rr}:run"),
        &format!("kind=action&runs_as=owner&exec=public&calls={cc}:run"),
        &format!(r#"function invoke(i){{ return compose("{cc}:run", i); }}"#),
    )
    .await;
    let route = format!("{rr}:run");
    ran(
        &mv(w, &x.mt, &route, &x.ad).await,
        "alice-accept",
        "control: alice's accept under the exact edge then the pattern",
    );
    reach_refused(&mv(w, &x.mt, &route, &x.md).await, "the pattern one hop below the switch");
    assert_eq!(w.text(&x.mt, &x.md, "ran").await, "", "the attacker's code did not run");
}
cell!(lent_reach_transitive_a_pattern_below_an_exact_edge_is_checked_against_its_own_caller, transitive);
cell_iso!(
    lent_reach_transitive_a_pattern_below_an_exact_edge_is_checked_against_its_own_caller_under_process_isolation,
    transitive
);
cell_atomic!(
    lent_reach_transitive_a_pattern_below_an_exact_edge_is_checked_against_its_own_caller_under_atomic_invocation,
    transitive
);

// ---- S3 an exact edge shadowed by an instance owner ---------------------------------------------------

/// carol owns ws/1 and deploys a more specific render over alice's ws/{id}:render. Without the rule the shadow
/// runs under alice's authority.
async fn shadow(w: &W) {
    let (_a, at) = person("sal");
    let (_c, ct) = person("scar");
    let (_b, bt) = person("sbob");
    let (ws, r) = (uniq("sws"), uniq("sr"));
    w.obj(&at, &ws).await;
    w.obj(&at, &r).await;
    let inst = format!("{ws}/1");
    child_obj(w, &ct, &inst).await;
    w.must_deploy(&at, &format!("{ws}/{{id}}:render"), "kind=action&exec=public", &fn_src("alice-render")).await;
    let route = format!("{r}:run");
    w.must_deploy(
        &at,
        &route,
        &format!("kind=action&runs_as=owner&exec=public&calls={inst}:render"),
        &pass_src(&format!("{inst}:render")),
    )
    .await;
    ran(&run(w, Some(&bt), &route).await, "alice-render", "control: before the shadow");
    w.must_deploy(&ct, &format!("{inst}:render"), "kind=action&exec=public", &fn_src("carol-render")).await;
    assert_eq!(
        body_of(&run(w, Some(&ct), &format!("{inst}:render")).await),
        "carol-render",
        "control: the shadow is live for a direct call"
    );
    reach_refused(&run(w, Some(&bt), &route).await, "after carol's shadow");
    drop_verb(w, &ct, &format!("{inst}:render")).await;
    ran(&run(w, Some(&bt), &route).await, "alice-render", "the shadow removed: the edge resolves to alice's again");
    w.must_deploy(&ct, &format!("{inst}:render"), "kind=action&exec=public", &fn_src("carol-render")).await;
    reach_refused(&run(w, Some(&bt), &route).await, "the shadow back");
    // The save is the vouching: alice writing R again with the shadow in place pins carol.
    resave(w, &at, &route).await;
    ran(&run(w, Some(&bt), &route).await, "carol-render", "after alice's re-save the shadow is a chosen owner");
}
cell!(lent_reach_s3_an_exact_edge_shadowed_by_an_instance_owner_is_refused_until_the_caller_is_saved, shadow);
cell_iso!(lent_reach_s3_an_exact_edge_shadowed_by_an_instance_owner_is_refused_until_the_caller_is_saved_under_process_isolation, shadow);
cell_atomic!(lent_reach_s3_an_exact_edge_shadowed_by_an_instance_owner_is_refused_until_the_caller_is_saved_under_atomic_invocation, shadow);

/// An edge that resolved to nothing at the caller's write pins nothing: alice's later definition runs (she is the
/// lender), carol's shadow is refused.
async fn unpinned_edge(w: &W) {
    let (_a, at) = person("ual");
    let (_c, ct) = person("ucar");
    let (_b, bt) = person("ubob");
    let (ws, r) = (uniq("uws"), uniq("ur"));
    w.obj(&at, &ws).await;
    w.obj(&at, &r).await;
    let inst = format!("{ws}/1");
    child_obj(w, &ct, &inst).await;
    let route = format!("{r}:run");
    w.must_deploy(
        &at,
        &route,
        &format!("kind=action&runs_as=owner&exec=public&calls={inst}:render"),
        &pass_src(&format!("{inst}:render")),
    )
    .await;
    assert_eq!(pins(w, &route), json!({}), "an edge that resolved to nothing records no owner");
    w.must_deploy(&at, &format!("{ws}/{{id}}:render"), "kind=action&exec=public", &fn_src("alice-render")).await;
    ran(&run(w, Some(&bt), &route).await, "alice-render", "control: alice's later definition runs");
    w.must_deploy(&ct, &format!("{inst}:render"), "kind=action&exec=public", &fn_src("carol-render")).await;
    reach_refused(&run(w, Some(&bt), &route).await, "carol's shadow over an unpinned edge");
}
cell!(lent_reach_an_edge_that_resolved_to_nothing_at_the_write_pins_no_one, unpinned_edge);
cell_iso!(lent_reach_an_edge_that_resolved_to_nothing_at_the_write_pins_no_one_under_process_isolation, unpinned_edge);

// ---- library pin ---------------------------------------------------------------------------------------

/// zed's lib verb reached by an exact edge alice's record pinned runs, and zed replacing his own code keeps
/// running; an operator reown to another principal answers the reach refusal, not ADR-0196's writer refusal.
#[tokio::test(flavor = "multi_thread")]
async fn lent_reach_a_pinned_library_owner_runs_and_a_reown_is_refused_before_the_writer_check() {
    for b in bk() {
        if !have_runner() {
            return;
        }
        let op = uniq("op");
        let w = reown_world(&b.store, &op);
        let (zed, zt) = person("rzed");
        let (_a, at) = person("ralice");
        let (bob, bt) = person("rbob");
        let (zl, r) = (uniq("rzl"), uniq("rr"));
        w.obj(&zt, &zl).await;
        w.obj(&at, &r).await;
        let (lib, route) = (format!("{zl}:fmt"), format!("{r}:run"));
        w.must_deploy(&zt, &lib, "kind=action&exec=public", &fn_src("zed-v1")).await;
        w.must_deploy(&at, &route, &format!("kind=action&runs_as=owner&exec=public&calls={lib}"), &pass_src(&lib))
            .await;
        ran(&run(&w, Some(&bt), &route).await, "zed-v1", "control: a shared library reached by a recorded exact edge");
        assert_eq!(pins(&w, &route), one(&lib, &zed), "the pin names the library's owner");
        put_code(&w, &zt, &lib, &fn_src("zed-v2"), "zed replaces his own code").await;
        ran(&run(&w, Some(&bt), &route).await, "zed-v2", "control: the pin is the owner, not the definition");
        let rr =
            w.req("POST", "/admin/reown", Some(&token(&op)), Some(json!({"from": zed, "to": bob, "path": zl}))).await;
        assert_eq!(rr.status, StatusCode::OK, "reown: {}", rr.text);
        assert_eq!(pins(&w, &route), one(&lib, &zed), "a reown keeps the record's pins");
        reach_refused(
            &run(&w, Some(&bt), &route).await,
            "the library now belongs to a principal nobody chose (reach before the writer check)",
        );
    }
}

/// A record with no pin member (stored before the member existed) refuses a foreign callee until its owner saves
/// it, and never refuses the lender's own verb.
async fn absent_member(w: &W) {
    let (_z, zt) = person("azed");
    let (_a, at) = person("aal");
    let (_b, bt) = person("abob");
    let (zl, own, r) = (uniq("azl"), uniq("aown"), uniq("ar"));
    w.obj(&zt, &zl).await;
    w.obj(&at, &own).await;
    w.obj(&at, &r).await;
    let (lib, mine, route) = (format!("{zl}:fmt"), format!("{own}:run"), format!("{r}:run"));
    w.must_deploy(&zt, &lib, "kind=action&exec=public", &fn_src("zed-v1")).await;
    w.must_deploy(&at, &mine, "kind=action&exec=public", &fn_src("alice-own")).await;
    let both =
        format!(r#"function invoke(i){{ var a=compose("{lib}",""); var b=compose("{mine}",""); return a+"+"+b; }}"#);
    w.must_deploy(&at, &route, &format!("kind=action&runs_as=owner&exec=public&calls={lib},{mine}"), &both).await;
    ran(&run(w, Some(&bt), &route).await, "zed-v1+alice-own", "control: both edges run");
    edit_record(w, &route, |m| {
        m.remove("call_owners");
    });
    let w2 = w.reload();
    reach_refused(
        &run(&w2, Some(&bt), &route).await,
        "an absent member reads empty, so the foreign library is refused (fail closed)",
    );
    let solo = format!("{own}:solo");
    w2.must_deploy(&at, &solo, &format!("kind=action&runs_as=owner&exec=public&calls={mine}"), &pass_src(&mine)).await;
    ran(&run(&w2, Some(&bt), &solo).await, "alice-own", "the lender's own verb needs no pin");
    resave(&w2, &at, &route).await;
    ran(&run(&w2, Some(&bt), &route).await, "zed-v1+alice-own", "the owner's save records the pins again");
}
cell!(lent_reach_a_record_with_no_pin_member_refuses_a_foreign_callee_until_saved, absent_member);

/// The pin member rides the stored record through the store's own serialization (Mem, Fs, PostgreSQL when set).
async fn pin_round_trip(w: &W) {
    let (_a, at) = person("rtal");
    let (zl, r) = (uniq("rtz"), uniq("rtr"));
    w.obj(&at, &zl).await;
    w.obj(&at, &r).await;
    let route = format!("{r}:run");
    w.must_deploy(&at, &format!("{zl}:fmt"), "kind=action&exec=public", &fn_src("v")).await;
    w.must_deploy(
        &at,
        &route,
        &format!("kind=action&runs_as=owner&exec=public&calls={zl}:fmt"),
        &pass_src(&format!("{zl}:fmt")),
    )
    .await;
    edit_record(w, &route, |m| {
        m.insert("call_owners".to_string(), one("x/1:v", "some-owner"));
    });
    assert_eq!(pins(w, &route), one("x/1:v", "some-owner"), "the member comes back from the store");
    edit_record(w, &route, |m| {
        m.remove("call_owners");
    });
    assert_eq!(pins(w, &route), json!({}), "an absent member reads empty");
}
cell!(lent_reach_the_pin_member_round_trips_through_the_store, pin_round_trip);

// ---- the record: when pins are written and kept ----------------------------------------------------------------

async fn deploy_caller(w: &W, at: &str, route: &str, edge: &str) {
    w.must_deploy(at, route, &format!("kind=action&runs_as=owner&exec=public&calls={edge},*:accept"), &pass_src(edge))
        .await;
}

/// Exact edges only; re-recorded by a deploy, a code replacement and a rollback from the registry at that moment;
/// kept by a policy write and a props write.
async fn pin_record(w: &W) {
    let (alice, at) = person("pal");
    let (carol, ct) = person("pcar");
    let (ws, r) = (uniq("pws"), uniq("pr"));
    w.obj(&at, &ws).await;
    w.obj(&at, &r).await;
    let inst = format!("{ws}/1");
    let (edge, route) = (format!("{inst}:render"), format!("{r}:run"));
    child_obj(w, &ct, &inst).await;
    w.must_deploy(&at, &format!("{ws}/{{id}}:render"), "kind=action&exec=public", &fn_src("alice-render")).await;
    deploy_caller(w, &at, &route, &edge).await;
    assert_eq!(
        pins(w, &route),
        one(&edge, &alice),
        "exact edges only (the *:accept pattern has none), to the owner it resolved to"
    );
    w.must_deploy(&ct, &edge, "kind=action&exec=public", &fn_src("carol-render")).await;
    assert_eq!(pins(w, &route), one(&edge, &alice), "a later shadow changes nothing in the record");
    let g = w.req("GET", &format!("/act/{route}/policy"), Some(&at), None).await;
    let rp = w.req("PUT", &format!("/act/{route}/policy"), Some(&at), Some(g.json)).await;
    assert_eq!(rp.status, StatusCode::NO_CONTENT, "policy write: {}", rp.text);
    assert_eq!(pins(w, &route), one(&edge, &alice), "a policy write keeps the pins");
    let props = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
    let rp = w.req("PUT", &format!("/act/{route}/props"), Some(&at), Some(props)).await;
    assert_eq!(rp.status, StatusCode::NO_CONTENT, "props write: {}", rp.text);
    assert_eq!(pins(w, &route), one(&edge, &alice), "a props write keeps the pins");
    resave(w, &at, &route).await;
    assert_eq!(pins(w, &route), one(&edge, &carol), "a code replacement records what the edge resolves to now");
    drop_verb(w, &ct, &edge).await;
    deploy_caller(w, &at, &route, &edge).await;
    assert_eq!(pins(w, &route), one(&edge, &alice), "a deploy records them again");
    // A different version, so the history holds the one to roll back to (a same-bytes save adds no entry).
    put_code(w, &at, &route, &format!("{} // v2", pass_src(&edge)), "v2").await;
    assert_eq!(
        pins(w, &route),
        one(&edge, &alice),
        "a code replacement with no shadow pins the owner of the definition"
    );
    w.must_deploy(&ct, &edge, "kind=action&exec=public", &fn_src("carol-render")).await;
    assert_eq!(pins(w, &route), one(&edge, &alice), "kept while the shadow stands");
    let (first, _) = head_entry(w, &at, &route, 0).await;
    let rb = w.req("POST", &format!("/act/{route}/rollback"), Some(&at), Some(first)).await;
    assert_eq!(rb.status, StatusCode::NO_CONTENT, "rollback: {}", rb.text);
    assert_eq!(pins(w, &route), one(&edge, &carol), "a rollback records them from the registry at that moment");
}
cell!(lent_reach_the_record_pins_exact_edges_and_rewrites_them_on_each_code_write, pin_record);

// ---- S2 a hook's pattern child shadowed by a child object's owner ------------------------------------------

/// alice's hook declares *:notify and composes the changed object's notify. carol owns a child of alice's
/// collection and shadows the class verb; without the rule the hook runs carol's code under alice's authority.
async fn hooks(w: &W) {
    let (_a, at) = person("hal");
    let (_c, ct) = person("hcar");
    let (h, m) = (uniq("hh"), uniq("hm"));
    w.obj(&at, &h).await;
    w.obj(&at, &m).await;
    w.must_deploy(&at, &format!("{h}/{{id}}:notify"), "kind=action&exec=public", &fn_src("alice-notify")).await;
    let hook = format!(
        r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var r; try {{ r = compose(String(e.object)+":notify",""); }} catch(x){{ r="refused"; }} obj.setAt("{m}","r",r); return "ok"; }}"#
    );
    w.must_deploy(&at, &format!("{h}/{{id}}:onChange"), "kind=action&calls=*:notify", &hook).await;
    let put = |tok: String, n: &'static str| {
        let h = h.clone();
        async move {
            // Public read, so alice's hook runs for carol's instances too.
            let body = json!({"v": "1", "$policy": {"read": ["public"]}});
            let rs = w.req("PUT", &format!("/act/{h}/{n}"), Some(&tok), Some(body)).await;
            assert!(rs.status.is_success(), "write {h}/{n}: {} {}", rs.status, rs.text);
        }
    };
    put(at.clone(), "1").await;
    put(at.clone(), "1").await;
    assert_eq!(
        w.text(&at, &m, "r").await,
        "alice-notify",
        "control: the hook composes alice's class verb for her own instance"
    );
    put(ct.clone(), "c").await;
    put(ct.clone(), "2").await;
    put(ct.clone(), "2").await;
    assert_eq!(
        w.text(&at, &m, "r").await,
        "alice-notify",
        "control: carol's instance with no shadow runs alice's class verb"
    );
    w.must_deploy(&ct, &format!("{h}/c:notify"), "kind=action&exec=public", &fn_src("carol-notify")).await;
    put(ct.clone(), "c").await;
    assert_eq!(
        w.text(&at, &m, "r").await,
        "refused",
        "the hook's pattern child shadowed by the child's owner is refused"
    );
    put(ct.clone(), "2").await;
    assert_eq!(
        w.text(&at, &m, "r").await,
        "alice-notify",
        "the refusal is per target: another instance runs the class verb"
    );
}
cell!(lent_reach_s2_a_hooks_pattern_child_shadowed_by_a_child_objects_owner_is_refused, hooks);
cell_iso!(
    lent_reach_s2_a_hooks_pattern_child_shadowed_by_a_child_objects_owner_is_refused_under_process_isolation,
    hooks
);
cell_atomic!(
    lent_reach_s2_a_hooks_pattern_child_shadowed_by_a_child_objects_owner_is_refused_under_atomic_invocation,
    hooks
);

// ---- S4 registration targets -----------------------------------------------------------------------------------

/// A schedule and a subscription to alice's ws/{id}:tick, then carol shadows ws/1:tick: the firing is an error
/// outcome and the shadow never runs. A registration to zed's verb (the target owner pinned at create) fires; a
/// firing child reached by *:x belonging to a stranger is refused.
async fn firings(w: &W) {
    let (_a, at) = person("fal");
    let (_c, ct) = person("fcar");
    let (_z, zt) = person("fzed");
    let (ws, mk, topic, zl) = (uniq("fws"), uniq("fmk"), uniq("ftopic"), uniq("fzl"));
    for o in [&ws, &mk, &topic] {
        w.obj(&at, o).await;
    }
    let inst = format!("{ws}/1");
    child_obj(w, &ct, &inst).await;
    w.must_deploy(&at, &format!("{ws}/{{id}}:tick"), "kind=action&exec=public", &tick_src(&mk, "alice")).await;
    let sid = w.schedule(&at, &format!("{inst}:tick")).await;
    let uid = w.subscription(&at, &topic, &format!("{inst}:tick")).await;
    w.sweep().await;
    assert_eq!(w.num(&at, &mk, "n").await, 1, "control: the schedule fires alice's class verb");
    assert_eq!(record(w, "schedules", &sid, &at).await["lastOutcome"], "ok", "control");
    w.deliver(&topic).await;
    assert_eq!(w.num(&at, &mk, "n").await, 2, "control: the subscription fires it");
    assert_eq!(record(w, "subscriptions", &uid, &at).await["lastOutcome"], "ok", "control");
    for (kind, id) in [("schedules", &sid), ("subscriptions", &uid)] {
        let rec = record(w, kind, id, &at).await;
        for k in ["targetOwner", "target_owner", "callOwners", "call_owners"] {
            assert!(rec.get(k).is_none(), "the pin stays server-side: {kind} shows {k}: {rec}");
        }
    }
    w.must_deploy(&ct, &format!("{inst}:tick"), "kind=action&exec=public", &tick_src(&mk, "carol")).await;
    w.sweep().await;
    assert_eq!(w.text(&at, &mk, "v").await, "alice", "nothing of carol's code ran for the schedule");
    assert_eq!(w.num(&at, &mk, "n").await, 2, "the shadow did not run for the schedule");
    let rec = record(w, "schedules", &sid, &at).await;
    assert_eq!(rec["lastOutcome"], "error", "{rec}");
    assert_eq!(rec["lastError"]["code"], "unavailable", "{rec}");
    w.deliver(&topic).await;
    assert_eq!(w.text(&at, &mk, "v").await, "alice", "nothing of carol's code ran for the subscription");
    assert_eq!(w.num(&at, &mk, "n").await, 2, "the shadow did not run for the subscription");
    let rec = record(w, "subscriptions", &uid, &at).await;
    assert_eq!(rec["lastOutcome"], "error", "{rec}");
    assert_eq!(rec["lastError"]["code"], "unavailable", "{rec}");

    // A registration to another owner's verb pins that owner at create.
    w.obj(&zt, &zl).await;
    w.must_deploy(&zt, &format!("{zl}:tick"), "kind=action&exec=public", &tick_src(&mk, "zed")).await;
    let zs = w.schedule(&at, &format!("{zl}:tick")).await;
    w.sweep().await;
    assert_eq!(w.text(&at, &mk, "v").await, "zed", "a registration to zed's verb fires it");
    assert_eq!(record(w, "schedules", &zs, &at).await["lastOutcome"], "ok");

    // A firing's child reached through *:x.
    let (j1, j2, ax, mx) = (uniq("fj"), uniq("fj"), uniq("fax"), uniq("fmx"));
    for o in [&j1, &j2, &ax] {
        w.obj(&at, o).await;
    }
    w.obj(&ct, &mx).await;
    w.must_deploy(&at, &format!("{ax}:x"), "kind=action&exec=public", &fn_src("alice-x")).await;
    w.must_deploy(&ct, &format!("{mx}:x"), "kind=action&exec=public", &fn_src("carol-x")).await;
    w.must_deploy(&at, &format!("{j1}:run"), "kind=action&exec=public&calls=*:x", &store_src(&format!("{ax}:x"))).await;
    w.must_deploy(&at, &format!("{j2}:run"), "kind=action&exec=public&calls=*:x", &store_src(&format!("{mx}:x"))).await;
    w.schedule(&at, &format!("{j1}:run")).await;
    w.schedule(&at, &format!("{j2}:run")).await;
    w.sweep().await;
    assert_eq!(w.text(&at, &j1, "r").await, "alice-x", "control: a firing's child that is the registrant's own runs");
    assert_eq!(
        w.text(&at, &j2, "r").await,
        "refused",
        "a firing's pattern child that belongs to a stranger is refused"
    );
}
cell!(lent_reach_s4_a_shadowed_registration_target_and_a_strangers_firing_child_are_refused, firings);
cell_iso!(
    lent_reach_s4_a_shadowed_registration_target_and_a_strangers_firing_child_are_refused_under_process_isolation,
    firings
);

/// The owner a registration pinned at create is durable: a state rebuilt from the same store still refuses the shadow.
async fn firing_pin_persists(w: &W) {
    let (_a, at) = person("pfal");
    let (_c, ct) = person("pfcar");
    let (ws, mk) = (uniq("pfws"), uniq("pfmk"));
    w.obj(&at, &ws).await;
    w.obj(&at, &mk).await;
    let inst = format!("{ws}/1");
    child_obj(w, &ct, &inst).await;
    w.must_deploy(&at, &format!("{ws}/{{id}}:tick"), "kind=action&exec=public", &tick_src(&mk, "alice")).await;
    let sid = w.schedule(&at, &format!("{inst}:tick")).await;
    let w2 = w.reload();
    w2.must_deploy(&ct, &format!("{inst}:tick"), "kind=action&exec=public", &tick_src(&mk, "carol")).await;
    w2.sweep().await;
    assert_eq!(w2.text(&at, &mk, "v").await, "", "nothing of carol's code ran");
    assert_eq!(w2.num(&at, &mk, "n").await, 0, "the reloaded registration refuses the shadow");
    assert_eq!(record(&w2, "schedules", &sid, &at).await["lastOutcome"], "error");
}
cell!(lent_reach_a_registrations_pinned_owner_survives_a_reload, firing_pin_persists);

/// A registration to a verb its target route reaches only through the ancestor walk (zed's `{id}` definition under a
/// concrete child) pins the owner of that resolved definition, so a shadow of the concrete route is refused.
async fn firing_pin_resolved(w: &W) {
    let (_a, at) = person("rsal");
    let (_c, ct) = person("rscar");
    let (_z, zt) = person("rszed");
    let (zws, mk) = (uniq("rszws"), uniq("rsmk"));
    w.obj(&zt, &zws).await;
    w.obj(&at, &mk).await;
    let inst = format!("{zws}/1");
    child_obj(w, &ct, &inst).await;
    w.must_deploy(&zt, &format!("{zws}/{{id}}:tick"), "kind=action&exec=public", &tick_src(&mk, "zed")).await;
    let sid = w.schedule(&at, &format!("{inst}:tick")).await;
    w.sweep().await;
    assert_eq!(w.text(&at, &mk, "v").await, "zed", "control: the registration to a resolved definition fires it");
    assert_eq!(record(w, "schedules", &sid, &at).await["lastOutcome"], "ok", "control");
    w.must_deploy(&ct, &format!("{inst}:tick"), "kind=action&exec=public", &tick_src(&mk, "carol")).await;
    w.sweep().await;
    assert_eq!(w.text(&at, &mk, "v").await, "zed", "nothing of carol's code ran");
    assert_eq!(w.num(&at, &mk, "n").await, 1, "the shadow did not run");
    let rec = record(w, "schedules", &sid, &at).await;
    assert_eq!(rec["lastOutcome"], "error", "{rec}");
    assert_eq!(rec["lastError"]["code"], "unavailable", "{rec}");
}
cell!(lent_reach_a_registration_pins_the_owner_of_the_definition_its_target_resolved_to, firing_pin_resolved);
cell_iso!(
    lent_reach_a_registration_pins_the_owner_of_the_definition_its_target_resolved_to_under_process_isolation,
    firing_pin_resolved
);

/// The firing's pin is scoped to one invoke and restored when it unwinds.
#[test]
fn lent_reach_the_firing_pin_is_scoped_to_one_invoke_and_restored_on_a_panic() {
    use crate::delegation::{firing_target_owner, with_firing_target_owner};
    assert_eq!(firing_target_owner(), None, "a thread starts with no pin");
    with_firing_target_owner(Some("zed".into()), || {
        assert_eq!(firing_target_owner().as_deref(), Some("zed"), "inside the firing");
        assert_eq!(with_firing_target_owner(None, firing_target_owner), None, "an invoke with no pin clears it");
        assert_eq!(firing_target_owner().as_deref(), Some("zed"), "and the pin is restored after it");
    });
    assert_eq!(firing_target_owner(), None, "a direct call on the same thread after a firing has none");
    let panicked = std::panic::catch_unwind(|| with_firing_target_owner(Some("zed".into()), || panic!("boom")));
    assert!(panicked.is_err());
    assert_eq!(firing_target_owner(), None, "an unwinding firing restores the pin");
}

// ---- a component caller's pins -------------------------------------------------------------------------------------

async fn probe_call(w: &W, tok: &str, route: &str, lib: &str) -> Resp {
    w.raw("POST", &format!("/act/{route}"), tok, "text/plain", format!("call {lib}").into_bytes()).await
}

/// A calling verb that is a component (obj-probe) keeps its pins across a policy write, which restates it from the
/// stored record rather than from the call list: the foreign library still runs.
#[tokio::test(flavor = "multi_thread")]
async fn lent_reach_a_policy_write_on_a_component_caller_keeps_its_pins() {
    let Some(probe) = crate::tests::set_subject_tests::have_probe() else { return };
    for b in bk() {
        if !have_runner() {
            return;
        }
        let w = W::new(b.store.clone()).expect("world");
        let (zed, zt) = person("cpzed");
        let (_a, at) = person("cpal");
        let (zl, r) = (uniq("cpzl"), uniq("cpr"));
        w.obj(&zt, &zl).await;
        w.obj(&at, &r).await;
        let (lib, route) = (format!("{zl}:fmt"), format!("{r}:run"));
        w.must_deploy(&zt, &lib, "kind=action&exec=public", &fn_src("zed-v1")).await;
        let q = format!("verb={route}&kind=action&runs_as=owner&exec=public&wall_ms=30000&object=allow&calls={lib}");
        let d = w.raw("POST", &format!("/act/modules?{q}"), &at, "application/wasm", probe.clone()).await;
        assert_eq!(
            d.status,
            StatusCode::CREATED,
            "deploy obj-probe: rebuild it with scripts/build-examples.sh ({})",
            d.text
        );
        ran(
            &probe_call(&w, &at, &route, &lib).await,
            "zed-v1",
            "control: the component's exact edge reaches the library",
        );
        assert_eq!(pins(&w, &route), one(&lib, &zed), "the component's record pins the library's owner");
        let g = w.req("GET", &format!("/act/{route}/policy"), Some(&at), None).await;
        let rp = w.req("PUT", &format!("/act/{route}/policy"), Some(&at), Some(g.json)).await;
        assert_eq!(rp.status, StatusCode::NO_CONTENT, "policy write: {}", rp.text);
        assert_eq!(pins(&w, &route), one(&lib, &zed), "a policy write on a component keeps the pins");
        ran(
            &probe_call(&w.reload(), &at, &route, &lib).await,
            "zed-v1",
            "and the library still runs (a lost pin would refuse it)",
        );
    }
}

// ---- natives and the anonymous principal ---------------------------------------------------------------------------

/// A host-implemented verb reached by a pattern runs: natives are trusted code.
#[tokio::test(flavor = "multi_thread")]
async fn lent_reach_a_native_reached_by_a_pattern_runs() {
    for b in bk() {
        if !have_runner() {
            return;
        }
        let (zed, _zt) = person("rnz");
        let (_a, at) = person("rna");
        let (_c, ct) = person("rnc");
        let store = b.store.clone();
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let handler: crate::wasm_exec::NativeHandler =
            Arc::new(|_ctx: &mut crate::wasm_exec::NativeCtx| Ok(b"native-ran".to_vec()));
        let spec = crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Action,
            crate::policy::Policy {
                owner: zed.clone(),
                read: vec![crate::policy::Subject::Public],
                execute: vec![crate::policy::Subject::Public],
                write: vec![crate::policy::Subject::Owner],
            },
        );
        exec.register_native_verb("rnat/{id}:nat", spec, handler);
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let w = W::from(finish(st, &store), store, None);
        let r = uniq("rn");
        w.obj(&at, &r).await;
        w.must_deploy(
            &at,
            &format!("{r}:run"),
            "kind=action&runs_as=owner&exec=public&calls=*:nat",
            &pass_src("rnat/1:nat"),
        )
        .await;
        let out = run(&w, Some(&ct), &format!("{r}:run")).await;
        ran(&out, "native-ran", "a native owned by another principal, reached by *:nat under a switch");
    }
}

/// An open host has no principal to lend to (a switch to anonymous lends nothing, ADR-0196 D1), so a pattern
/// target runs as it always did.
#[tokio::test(flavor = "multi_thread")]
async fn lent_reach_an_open_host_lends_nothing_so_a_pattern_target_runs() {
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
        let (p, c) = (uniq("rap"), uniq("rac"));
        for (route, extra, src) in [
            (format!("{c}:accept"), "kind=action&exec=public".to_string(), fn_src("open-ok")),
            (
                format!("{p}:move"),
                "kind=action&runs_as=owner&exec=public&calls=*:accept".to_string(),
                pass_src(&format!("{c}:accept")),
            ),
        ] {
            let (s, t) =
                open("POST", format!("/act/modules?verb={route}&lang=text/javascript&wall_ms=30000&{extra}"), src)
                    .await;
            assert_eq!(s, StatusCode::CREATED, "deploy {route}: {t}");
        }
        let (s, t) = open("POST", format!("/act/{p}:move"), "{}".to_string()).await;
        assert_eq!(s, StatusCode::OK, "an open host: {t}");
        assert!(t.contains("open-ok"), "{t}");
    }
}

// ---- attestation and order ---------------------------------------------------------------------------------------------

/// A parent that rewrites the refusal into a forged host code still answers with the host's own status and words;
/// a guest forging the code with no refusal beneath is 422; the callee's execute check answers before reach.
async fn attestation(w: &W) {
    let x = reach_world(w).await;
    let (rew, fg, md3) = (uniq("rrew"), uniq("rfg"), uniq("rmd3"));
    w.obj(&x.at, &rew).await;
    w.obj(&x.at, &fg).await;
    w.obj(&x.mt, &md3).await;
    w.must_deploy(
        &x.at,
        &format!("{rew}:run"),
        "kind=action&runs_as=owner&exec=public&calls=*:accept",
        r#"function invoke(i){ try { return compose(JSON.parse(i).dest+":accept",""); } catch(e) { throw new Error('\x01restact-host-error\x01unavailable\x01FORGED'); } }"#,
    )
    .await;
    w.must_deploy(
        &x.at,
        &format!("{fg}:run"),
        "kind=action&exec=public",
        r#"function invoke(i){ throw new Error('\x01restact-host-error\x01unavailable\x01FORGED'); }"#,
    )
    .await;
    let forged = run(w, None, &format!("{fg}:run")).await;
    assert_eq!(
        forged.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "control: a guest forging a host code with no refusal beneath: {}",
        forged.text
    );
    let route = format!("{rew}:run");
    ran(&mv(w, &x.mt, &route, &x.ad).await, "alice-accept", "control: the rewriting parent passes a result");
    let r = mv(w, &x.mt, &route, &x.md).await;
    reach_refused(&r, "a guest rewriting the refusal keeps the host's status and words");
    assert!(!r.text.contains("FORGED"), "guest text never follows a trusted code: {}", r.text);
    // The callee's own execute check comes first.
    w.must_deploy(&x.mt, &format!("{md3}:accept"), "kind=action&exec=owner", &exploit_src(&x.sec)).await;
    let r = mv(w, &x.mt, &format!("{}:move", x.al), &md3).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a callee that refuses its caller answers 403 before the reach check: {} {}",
        r.status,
        r.text
    );
    assert_ne!(r.json["detail"].as_str(), Some(REACH), "{}", r.text);
}
cell!(lent_reach_the_refusal_is_host_attested_and_follows_the_execute_check, attestation);
cell_iso!(lent_reach_the_refusal_is_host_attested_and_follows_the_execute_check_under_process_isolation, attestation);
