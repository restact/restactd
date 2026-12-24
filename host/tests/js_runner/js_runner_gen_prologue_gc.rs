//! A generator's parameter initialiser that creates a closure over `this`, `arguments` or the function's own name,
//! a mapped `arguments` object shared with a body closure or outliving its generator, and a generator held only by
//! its own frame, must keep the values they read alive across a collection (quickjs-ng#1910). The verb is plain
//! script with nothing hostile in it: the bug is the engine freeing the generator's frame values while a closure
//! still reads them, then walking the freed object on the next collection. Runs the real js_runner.wasm, so it sees the wasm32 build. Skipped when the runner is not
//! built; a panic under RESTACT_REQUIRE_JS=1.
use crate::js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome};

/// Cycle garbage past the collection threshold, so a collection runs inside the verb.
const GC: &str = "function gc(){ for (var i=0;i<60000;i++){ var c={}; c.self=c; } } \
    function alive(ref, what){ gc(); return ref.deref() !== undefined ? '' : what + ' collected;'; }";

fn debug_of(s: &str) -> String {
    let bytes: Vec<String> = s.bytes().map(|b| format!("U8({b})")).collect();
    format!("Result(Ok(Some(List([{}]))))", bytes.join(", "))
}

/// The body runs in invoke(); it appends a reason to `bad` for each wrong value and the verb answers "ok" or the reasons.
/// A trap, an unreachable backstop or a wrong answer all fail the cell with the outcome named.
fn cell(body: &str) {
    let Some(sh) = shared() else { return };
    // The verdict is logged as well as returned, so a cell that ends another way still names what it saw.
    let script = format!("{GC} function invoke(i){{ var bad=''; globalThis.leaked=null; {body} gc(); gc(); log('cell:' + (bad || 'ok')); return bad || 'ok'; }}");
    let r = run(sh, &script, &Opts { fuel: 40_000_000_000, ..Opts::default() });
    let ended = matches!(&r.outcome, Outcome::Returned(s) if *s == debug_of("ok"));
    assert!(
        ended && r.logged("cell:ok"),
        "the verb must answer ok after the collections; a trap or another answer is the engine walking a freed frame value: {:?} {:?}",
        r.outcome,
        r.logs
    );
}

fn a_generator_initialiser_closure_over_this_keeps_this_alive_on_the_runner() {
    cell(
        "var ref; (function(){ function* gen(a = (leaked = () => this)) { yield 1; } var o = {tag:'this'}; \
         ref = new WeakRef(o); o.g = gen.call(o); })(); bad += alive(ref, 'this'); \
         if (leaked().tag !== 'this' || leaked().g.next().value !== 1) bad += 'this wrong;';",
    );
}

fn an_async_generator_initialiser_closure_over_this_keeps_this_alive_on_the_runner() {
    cell(
        "var ref; (function(){ async function* gen(a = (leaked = () => this)) { yield 1; } var o = {tag:'async'}; \
         ref = new WeakRef(o); o.g = gen.call(o); })(); bad += alive(ref, 'async this'); \
         if (leaked().tag !== 'async') bad += 'async this wrong;';",
    );
}

fn a_generator_initialiser_closure_over_its_own_name_keeps_the_frame_alive_on_the_runner() {
    cell(
        "var ref; (function(){ var gen = function* self(o, a = (leaked = () => self)) {}; var o = {tag:'name'}; \
         ref = new WeakRef(o); o.g = gen(o); })(); bad += alive(ref, 'name'); \
         if (typeof leaked() !== 'function') bad += 'name wrong;';",
    );
}

fn a_generator_initialiser_closure_over_arguments_keeps_them_alive_on_the_runner() {
    cell(
        "var ref; (function(){ function* gen(a = (leaked = () => arguments)) {} var g = gen(undefined, 2); \
         var args = leaked(); ref = new WeakRef(args); args.g = g; })(); bad += alive(ref, 'arguments'); \
         if (leaked().length !== 2) bad += 'arguments wrong;';",
    );
}

fn a_mapped_argument_shared_with_a_generator_body_closure_survives_a_collection_on_the_runner() {
    cell(
        "var GF = (function*(){}).constructor, AGF = (async function*(){}).constructor; \
         [GF, AGF].forEach(function(ctor){ var ref; (function(){ \
           var gen = ctor('a', 'arguments; leaked = (v) => (v ? (a = v) : a); yield;'); var g = gen(0); g.next(); \
           var o = {g: g, tag:'mapped'}; ref = new WeakRef(o); leaked(o); })(); \
           bad += alive(ref, 'mapped argument'); if (leaked().tag !== 'mapped') bad += 'mapped wrong;'; });",
    );
}

fn a_mapped_arguments_object_outliving_its_generator_survives_a_collection_on_the_runner() {
    cell(
        r#"var GF = (function*(){}).constructor, ref; (function(){
           var gen = GF('a', 'leaked = arguments; yield;'); var g = gen(0); g.next();
           var o = {g: g, tag:'arguments'}; ref = new WeakRef(o); leaked[0] = o; })();
           bad += alive(ref, 'the mapped arguments object');
           if (leaked[0].tag !== 'arguments' || leaked[0].g.next().done !== true) bad += 'arguments object wrong;';"#,
    );
}

fn a_generator_held_only_by_its_own_frame_survives_a_collection_on_the_runner() {
    cell(
        r#"var GF = (function*(){}).constructor, ref; (function(){
           var gen = GF('self', 'leaked = arguments; self = yield 1; yield 2;'); var g = gen(0);
           ref = new WeakRef(g); g.next(); g.next(g); })();
           bad += alive(ref, 'a generator held by its own frame');
           if (leaked[0].next().done !== true) bad += 'held generator wrong;';"#,
    );
}

/// Guard: the harness and the collector are sound where no initialiser closure exists, so a red above is the engine.
fn the_same_collections_over_a_plain_generator_answer_ok() {
    cell(
        "var ref; (function(){ function* gen(a) { yield a; } var o = {tag:'plain'}; ref = new WeakRef(o); \
         o.g = gen(o); o.self = o; })(); var kept = alive(ref, 'plain'); if (kept === '') bad += 'a dropped cycle survived;';",
    );
}

#[test]
fn js_runner_gen_prologue_gc_batch_01() {
    batch!(
        a_generator_initialiser_closure_over_this_keeps_this_alive_on_the_runner,
        an_async_generator_initialiser_closure_over_this_keeps_this_alive_on_the_runner,
        a_generator_initialiser_closure_over_its_own_name_keeps_the_frame_alive_on_the_runner,
        a_generator_initialiser_closure_over_arguments_keeps_them_alive_on_the_runner,
        a_mapped_argument_shared_with_a_generator_body_closure_survives_a_collection_on_the_runner,
        a_mapped_arguments_object_outliving_its_generator_survives_a_collection_on_the_runner,
    );
}

#[test]
fn js_runner_gen_prologue_gc_batch_02() {
    batch!(
        a_generator_held_only_by_its_own_frame_survives_a_collection_on_the_runner,
        the_same_collections_over_a_plain_generator_answer_ok,
    );
}
