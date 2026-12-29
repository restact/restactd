/* Memory cells for the QuickJS engine, each named by the Telegram fork or quickjs-ng (cng) commit whose fix it checks
 * (TelegramMessenger/quickjs, quickjs-ng/quickjs, MIT). Most fail the allocator at every point of a script; the rest run
 * a script that reaches a memory fix with no failed allocation. Run one cell per process: ./memlimit-asan <cell>; a
 * fault under AddressSanitizer, a failed assert or a leak abort is a failing cell. Built by run.sh. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdbool.h>
#include <stdarg.h>
#include <signal.h>
#include <unistd.h>
#include "quickjs.h"
#include "cutils.h"

/* a failed cell exits 1: an abort would leave a core dump record for every red cell */
#undef assert
#define assert(c) do { if (!(c)) { fprintf(stderr, "Assertion failed: %s (%s:%d)\n", #c, __FILE__, __LINE__); exit(1); } } while (0)

/* Defined by the engine, declared in no header. A refusal stops the runtime until the embedder starts its next call
 * (ADR-0179), so a cell that makes another call on the runtime after one resets it first. */
void JS_ResetStopping(JSRuntime *rt);

static JSRuntime *new_runtime(void)
{
    JSRuntime *rt = JS_NewRuntime();
    if (rt)
        JS_SetDumpFlags(rt, JS_ABORT_ON_LEAKS);
    return rt;
}

static JSValue eval(JSContext *ctx, const char *code)
{
    return JS_Eval(ctx, code, strlen(code), "<input>", JS_EVAL_TYPE_GLOBAL);
}

typedef struct { size_t size; size_t reserved; } AllocFailureHeader;
/* min_size, when set, fails every request of at least that many bytes and no other; min_calloc_size does the same for
 * zeroed requests alone (the hash tables); span, when set, fails that many requests in a row from fail_at on instead of one */
static struct { bool armed; long requests; long fail_at; long span; size_t min_size; size_t min_calloc_size; } alloc_failure;

static bool alloc_failure_hits(void)
{
    long n;
    if (!alloc_failure.armed)
        return false;
    n = ++alloc_failure.requests;
    return n >= alloc_failure.fail_at && n < alloc_failure.fail_at + (alloc_failure.span ? alloc_failure.span : 1);
}
static bool alloc_failure_too_big(size_t size)
{
    return alloc_failure.armed && alloc_failure.min_size && size >= alloc_failure.min_size;
}
static void *alloc_failure_malloc(void *opaque, size_t size)
{
    AllocFailureHeader *h;
    if (alloc_failure_hits() || alloc_failure_too_big(size)) return NULL;
    h = malloc(sizeof(*h) + size);
    if (!h) return NULL;
    h->size = size;
    return h + 1;
}
static void *alloc_failure_calloc(void *opaque, size_t count, size_t size)
{
    void *ptr;
    if (alloc_failure.armed && alloc_failure.min_calloc_size && count * size >= alloc_failure.min_calloc_size)
        return NULL;
    ptr = alloc_failure_malloc(opaque, count * size);
    if (ptr) memset(ptr, 0, count * size);
    return ptr;
}
static void alloc_failure_free(void *opaque, void *ptr)
{
    if (ptr) free((AllocFailureHeader *)ptr - 1);
}
static void *alloc_failure_realloc(void *opaque, void *ptr, size_t size)
{
    AllocFailureHeader *h = ptr ? (AllocFailureHeader *)ptr - 1 : NULL;
    if ((!h || size > h->size) && (alloc_failure_hits() || alloc_failure_too_big(size))) return NULL;
    h = realloc(h, sizeof(*h) + size);
    if (!h) return NULL;
    h->size = size;
    return h + 1;
}
static size_t alloc_failure_usable_size(const void *ptr)
{
    return ptr ? ((const AllocFailureHeader *)ptr - 1)->size : 0;
}
static const JSMallocFunctions failing_mf = {
    alloc_failure_calloc, alloc_failure_malloc, alloc_failure_free,
    alloc_failure_realloc, alloc_failure_usable_size,
};

static long compile_with_alloc_failure(const char *src, int eval_type, long fail_at)
{
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSValue ret;
    long requests;

    alloc_failure.requests = 0;
    alloc_failure.fail_at = fail_at;
    alloc_failure.armed = true;
    ret = JS_Eval(ctx, src, strlen(src), "<alloc>", eval_type | JS_EVAL_FLAG_COMPILE_ONLY);
    alloc_failure.armed = false;
    requests = alloc_failure.requests;
    if (!fail_at)
        assert(!JS_IsException(ret));
    if (!JS_IsException(ret) && eval_type == JS_EVAL_TYPE_GLOBAL)
        ret = JS_EvalFunction(ctx, ret);
    if (JS_IsException(ret))
        JS_FreeValue(ctx, JS_GetException(ctx));
    JS_FreeValue(ctx, ret);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return requests;
}

static void sweep_compile(const char *src, int eval_type)
{
    long n, requests = compile_with_alloc_failure(src, eval_type, 0);
    assert(requests > 0);
    for (n = 1; n <= requests; n++)
        compile_with_alloc_failure(src, eval_type, n);
}

/* calls go() with each growing allocation failing in turn, then asks check() whether script sees the exception marker as a value */
static void stored_exception_value(const char *setup)
{
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSValue global, go, check, ret;
    long n, requests;

    alloc_failure.armed = false;
    ret = JS_Eval(ctx, setup, strlen(setup), "<setup>", JS_EVAL_TYPE_GLOBAL);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    global = JS_GetGlobalObject(ctx);
    go = JS_GetPropertyStr(ctx, global, "go");
    check = JS_GetPropertyStr(ctx, global, "check");
    assert(JS_IsFunction(ctx, go) && JS_IsFunction(ctx, check));
    requests = 1;
    for (n = 0; n <= requests; n++) {
        alloc_failure.requests = 0;
        alloc_failure.fail_at = n;
        alloc_failure.armed = true;
        ret = JS_Call(ctx, go, JS_UNDEFINED, 0, NULL);
        alloc_failure.armed = false;
        if (n == 0) {
            assert(!JS_IsException(ret));
            requests = alloc_failure.requests;
        }
        JS_FreeValue(ctx, ret);
        JS_FreeValue(ctx, JS_GetException(ctx));
        JS_ResetStopping(rt);
        ret = JS_Call(ctx, check, JS_UNDEFINED, 0, NULL);
        assert(JS_IsBool(ret) && !JS_VALUE_GET_BOOL(ret));
    }
    JS_FreeValue(ctx, check);
    JS_FreeValue(ctx, go);
    JS_FreeValue(ctx, global);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* A refused allocation builds its out-of-memory error, and building an object may collect: it must not, because the
 * caller is a raw allocator that relies on never collecting. Only the large string fails, so the error object still
 * builds and the guard on rt->in_out_of_memory is what keeps the cycle alive. */
static void c4322ed3_out_of_memory_exception_runs_no_gc(void)
{
    static const char setup_code[] =
        "var cycle = {};\n"
        "cycle.self = cycle;\n"
        "globalThis.probe = new WeakRef(cycle);\n"
        "cycle = null;\n"
        "globalThis.alive = () => probe.deref() !== undefined;\n"
        "globalThis.grow = (n) => { 'x'.repeat(n); };\n"
        "grow(1);\n"; /* String.prototype.repeat is created on first use, and creating it would collect */
    JSValue global_object, alive, func, size, ret;
    JSRuntime *rt, *crt;
    JSContext *ctx, *cctx, *job_ctx;

    alloc_failure.armed = false;
    alloc_failure.min_size = 0;
    /* control: where a collection may run it does collect the cycle, so a survivor below is the fix at work */
    crt = JS_NewRuntime2(&failing_mf, NULL);
    cctx = JS_NewContext(crt);
    ret = eval(cctx, setup_code);
    assert(!JS_IsException(ret));
    JS_FreeValue(cctx, ret);
    while (JS_IsJobPending(crt))
        assert(JS_ExecutePendingJob(crt, &job_ctx) >= 0);
    JS_RunGC(crt);
    ret = eval(cctx, "alive()");
    assert(JS_ToBool(cctx, ret) == 0);
    JS_FreeContext(cctx);
    JS_FreeRuntime(crt);

    rt = JS_NewRuntime2(&failing_mf, NULL);
    JS_SetGCThreshold(rt, (size_t)-1);
    ctx = JS_NewContext(rt);
    ret = eval(ctx, setup_code);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    /* a WeakRef keeps its target until the job ends; without this the cycle is held and the cell proves nothing */
    while (JS_IsJobPending(rt))
        assert(JS_ExecutePendingJob(rt, &job_ctx) >= 0);
    global_object = JS_GetGlobalObject(ctx);
    alive = JS_GetPropertyStr(ctx, global_object, "alive");
    func = JS_GetPropertyStr(ctx, global_object, "grow");
    assert(JS_IsFunction(ctx, func));
    size = JS_NewInt32(ctx, 100000);
    JS_SetGCThreshold(rt, 0);
    alloc_failure.min_size = 50000;
    alloc_failure.armed = true;
    ret = JS_Call(ctx, func, JS_UNDEFINED, 1, (JSValueConst *)&size);
    alloc_failure.armed = false;
    alloc_failure.min_size = 0;
    JS_SetGCThreshold(rt, (size_t)-1);
    assert(JS_IsException(ret));
    JS_FreeValue(ctx, JS_GetException(ctx));
    JS_FreeValue(ctx, ret);
    JS_FreeValue(ctx, func);
    JS_ResetStopping(rt);
    ret = JS_Call(ctx, alive, JS_UNDEFINED, 0, NULL);
    assert(JS_ToBool(ctx, ret) == 1);
    JS_FreeValue(ctx, alive);
    JS_FreeValue(ctx, global_object);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static void c05fb7b4_finalization_registry_job_oom(void)
{
    static const char setup_code[] =
        "globalThis.calls = 0;\n"
        "globalThis.registry = new FinalizationRegistry(() => { calls++; });\n"
        "globalThis.targets = [{}, {}];\n"
        "registry.register(targets[0], 0);\n"
        "registry.register(targets[1], 1);\n"
        "globalThis.drop = (i) => { targets[i] = null; };\n";
    JSValue global_object, func, arg, ret;
    JSContext *ctx, *job_ctx;
    JSRuntime *rt;

    rt = new_runtime();
    ctx = JS_NewContext(rt);
    ret = eval(ctx, setup_code);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    global_object = JS_GetGlobalObject(ctx);
    func = JS_GetPropertyStr(ctx, global_object, "drop");
    assert(JS_IsFunction(ctx, func));
    arg = JS_NewInt32(ctx, 0);
    JS_SetMemoryLimit(rt, 1);
    ret = JS_Call(ctx, func, JS_UNDEFINED, 1, (JSValueConst *)&arg);
    JS_SetMemoryLimit(rt, 0);
    assert(JS_IsUndefined(ret));
    assert(!JS_HasException(ctx));
    assert(!JS_IsJobPending(rt));
    JS_ResetStopping(rt);
    arg = JS_NewInt32(ctx, 1);
    ret = JS_Call(ctx, func, JS_UNDEFINED, 1, (JSValueConst *)&arg);
    assert(JS_IsUndefined(ret));
    assert(JS_ExecutePendingJob(rt, &job_ctx) == 1);
    assert(!JS_IsJobPending(rt));
    ret = JS_GetPropertyStr(ctx, global_object, "calls");
    assert(JS_VALUE_GET_TAG(ret) == JS_TAG_INT && JS_VALUE_GET_INT(ret) == 1);
    JS_FreeValue(ctx, func);
    JS_FreeValue(ctx, global_object);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static void cc8af6d2_regexp_last_index_out_of_memory(void)
{
    static const char setup[] =
        "var P = Object.create(RegExp.prototype);\n"
        "function NT() {}\n"
        "NT.prototype = P;\n"
        "var keep = Object.create(P);\n"
        "var re;\n"
        "function construct() { re = Reflect.construct(RegExp, ['(?<n>a)', 'g'], NT); }\n"
        "function check() { return typeof re === 'object' && !Object.getOwnPropertyDescriptor(re, 'lastIndex'); }\n"
        "construct();\n"
        "check();\n"
        "re = undefined;\n";
    JSRuntime *rt = JS_NewRuntime();
    JSContext *ctx = JS_NewContext(rt);
    JSMemoryUsage stats;
    JSValue ret, global, construct, check;
    uint32_t headroom;
    int failed = 0, constructed = 0;

    ret = eval(ctx, setup);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    global = JS_GetGlobalObject(ctx);
    construct = JS_GetPropertyStr(ctx, global, "construct");
    check = JS_GetPropertyStr(ctx, global, "check");
    for (headroom = 0; headroom < 4096 && !constructed; headroom += 8) {
        JS_ComputeMemoryUsage(rt, &stats);
        JS_SetMemoryLimit(rt, (size_t)stats.malloc_size + headroom);
        ret = JS_Call(ctx, construct, JS_UNDEFINED, 0, NULL);
        JS_SetMemoryLimit(rt, 0);
        if (JS_IsException(ret)) failed++; else constructed++;
        JS_FreeValue(ctx, JS_GetException(ctx));
        JS_FreeValue(ctx, ret);
        JS_ResetStopping(rt);
        ret = JS_Call(ctx, check, JS_UNDEFINED, 0, NULL);
        assert(JS_IsBool(ret) && !JS_VALUE_GET_BOOL(ret));
    }
    assert(failed > 0 && constructed > 0);
    JS_FreeValue(ctx, check);
    JS_FreeValue(ctx, construct);
    JS_FreeValue(ctx, global);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static void c4d92d1a_parser_allocation_failure(void)
{
    static const char script[] =
        "var out = [];\n"
        "function unit(a) {\n"
        "  let b = a + 1, j = 0;\n"
        "  { let c = a * 2; { const d = c + b; out.push(d); } }\n"
        "  for (let i = 0; i < 2; i++) { let g = i; out.push(() => g + b); }\n"
        "  for (const k in {x: 1}) { out.push(k); }\n"
        "  for (const [p, q = 3] of [[1]]) { out.push(p + q); }\n"
        "  outer: for (let x = 0; x < 2; x++) {\n"
        "    for (let y = 0; y < 2; y++) { if (y) continue outer; out.push(x); }\n"
        "  }\n"
        "  switch (a) { default: out.push(9); case 0: { let s = 0; out.push(s); }\n"
        "    break; case 1: out.push(1); }\n"
        "  try { throw new Error('e'); } catch ({message}) { out.push(message); }\n"
        "  finally { out.push(3); }\n"
        "  with ({w: 7}) { out.push(w); }\n"
        "  class Base { #p = 1; static s = 2; f = 3; get p() { return this.#p; }\n"
        "    static { Base.t = 5; } m() { return super.toString; } }\n"
        "  class Derived extends Base { m(...r) { return r.length + this.p; } }\n"
        "  out.push(new Derived().m(1, 2), Base.t);\n"
        "  const o = { a, ['k' + a]: 1, get g() { return 1; }, ...{sp: 1} };\n"
        "  let { a: d0, ...rest } = o; [d0, j] = [j, d0];\n"
        "  out.push(`t${a}u${b}`, /(?<y>\\d+)-(?<m>\\d+)/.exec('1-2').groups.m,\n"
        "           o?.g?.x, a ?? b, 2 ** 3, rest.sp);\n"
        "  { using r = { [Symbol.dispose]() { out.push('d'); } }; }\n"
        "  out.push(eval('let ev = a + 1; ev'), 1.5, 2.5, 'str',\n"
        "           function () { return a; }());\n"
        "  function* gen() { yield* [1, 2]; }\n"
        "  async function af() { await 0; for await (const v of []) {} }\n"
        "  out.push([...gen()].length, typeof af);\n"
        "  return out.length;\n"
        "}\n"
        "unit(0) + unit(1);\n";
    static const char module[] =
        "export const c = 1;\n"
        "export function f(x = 1, ...r) { return x + r.length; }\n"
        "export default class { static #p = 1; static p() { return this.#p; } }\n"
        "const t = await 0;\n"
        "for (const z of [t]) { let q = z; }\n"
        "export { t as u };\n";
    sweep_compile(script, JS_EVAL_TYPE_GLOBAL);
    sweep_compile(module, JS_EVAL_TYPE_MODULE);
}

/* Nested blocks, loops and a class in one function so that fd->scopes[] has to grow under a failing allocator. This cell
 * goes red without the sticky buffer error of 4d92d1a; it stays green with only the push_scope fix of 9184c72 and
 * a11af65 reversed, which c4d92d1a_parser_allocation_failure catches (an unresolved label in resolve_labels). */
static void c9184c72_parser_scope_allocation_failure(void)
{
    static char src[1 << 15];
    size_t len = 0;
    int i, depth = 40;

    len += snprintf(src + len, sizeof(src) - len, "function f(a) {\n");
    for (i = 0; i < depth; i++)
        len += snprintf(src + len, sizeof(src) - len,
                        "{ let v%d = a; for (let i%d = 0; i%d < 1; i%d++) { const w%d = v%d;\n",
                        i, i, i, i, i, i);
    len += snprintf(src + len, sizeof(src) - len, "class K { m() { return a; } }\n");
    for (i = 0; i < depth; i++)
        len += snprintf(src + len, sizeof(src) - len, "} }\n");
    len += snprintf(src + len, sizeof(src) - len,
                    "try { a; } catch (e) { let z = e; }\n"
                    "switch (a) { case 1: { let s = 1; } }\n"
                    "label: { let q = 1; }\n}\nf(1);\n");
    sweep_compile(src, JS_EVAL_TYPE_GLOBAL);
}

static void cb02310a_parser_label_out_of_memory(void)
{
    static char src[1 << 16];
    size_t len = 0;
    int unit = 0;
    uint32_t headroom;
    int oom_seen = 0;

    while (len + 128 < sizeof(src)) {
        int n = snprintf(src + len, sizeof(src) - len,
            "for(const z%d of[0]){let q=z%d;}"
            "for(let i%d=0;i%d<1;i%d++){let c=i%d;}"
            "let[a%d,b%d]=[0,1];\n",
            unit, unit, unit, unit, unit, unit, unit, unit);
        if (n <= 0 || (size_t)n >= sizeof(src) - len)
            break;
        len += (size_t)n;
        unit++;
    }
    {
        JSRuntime *rt = JS_NewRuntime();
        JSContext *ctx = JS_NewContext(rt);
        JSValue ret = JS_Eval(ctx, src, len, "<label>", JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_COMPILE_ONLY);
        assert(!JS_IsException(ret));
        JS_FreeValue(ctx, ret);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
    for (headroom = 0; headroom < 4u * 1024 * 1024; headroom += 48 * 1024) {
        JSRuntime *rt = JS_NewRuntime();
        JSContext *ctx = JS_NewContext(rt);
        JSMemoryUsage stats;
        JSValue ret;

        JS_ComputeMemoryUsage(rt, &stats);
        JS_SetMemoryLimit(rt, (size_t)stats.malloc_size + headroom);
        ret = JS_Eval(ctx, src, len, "<label>", JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_COMPILE_ONLY);
        if (JS_IsException(ret)) {
            JSValue e = JS_GetException(ctx);
            const char *str;
            JS_SetMemoryLimit(rt, 0);
            str = JS_ToCString(ctx, e);
            if (str != NULL && strstr(str, "out of memory") != NULL)
                oom_seen = 1;
            JS_FreeCString(ctx, str);
            JS_FreeValue(ctx, e);
        } else {
            JS_SetMemoryLimit(rt, 0);
        }
        JS_FreeValue(ctx, ret);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
    assert(oom_seen);
}

static void ce03318f_regexp_allocation_failure(void)
{
    char src[2048], filler[400];

    memset(filler, 'a', sizeof(filler));
    snprintf(src, sizeof(src),
             "[/(.)%.218s\\1*/, /(.)%.218s[a-c]+/, /(.)%.331s.\\1{2,3}/,"
             " /(.)%.331s.[^a-c]?/i, /(.)\\1*/, /(?<n>.)\\k<n>+/, /(.)[a-c]*/,"
             " /.[a-c]*/y, /(?<=(.)\\1*)/, /(.)[\\q{ab|c}]*/v].length;",
             filler, filler, filler, filler);
    sweep_compile(src, JS_EVAL_TYPE_GLOBAL);
}

static void ced94da4_array_length_oom(void)
{
    static const char setup_code[] =
        "globalThis.kept = [];\n"
        "globalThis.f = () => {\n"
        "    for (let i = 0; i < 4; i++) {\n"
        "        const C = class extends Array {};\n"
        "        kept.push(Object.create(C.prototype), new C());\n"
        "    }\n"
        "};\n"
        "f();\n";
    JSValue global_object, func, ret;
    JSMemoryUsage stats;
    uint32_t headroom;
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);

    global_object = JS_GetGlobalObject(ctx);
    ret = eval(ctx, setup_code);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    func = JS_GetPropertyStr(ctx, global_object, "f");
    assert(JS_IsFunction(ctx, func));
    for (headroom = 0; headroom < 16384; headroom += 8) {
        JS_RunGC(rt);
        JS_ComputeMemoryUsage(rt, &stats);
        JS_SetMemoryLimit(rt, (size_t)stats.malloc_size + headroom);
        ret = JS_Call(ctx, func, JS_UNDEFINED, 0, NULL);
        JS_SetMemoryLimit(rt, 0);
        JS_FreeValue(ctx, ret);
        JS_FreeValue(ctx, JS_GetException(ctx));
        JS_ResetStopping(rt);
    }
    JS_FreeValue(ctx, func);
    JS_FreeValue(ctx, global_object);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static void cec27050_for_in_out_of_memory(void)
{
    static const char code[] =
        "var s = 'ab'.repeat(2000);\n"
        "function take() { var t = s; s = null; return t; }\n"
        "function run() { for (var k in take()) break; }\n";
    uint32_t headroom;
    int oom_seen = 0;

    for (headroom = 0; headroom < 256; headroom += 8) {
        JSRuntime *rt = JS_NewRuntime();
        JSContext *ctx = JS_NewContext(rt);
        JSMemoryUsage stats;
        JSValue ret, global, run;

        ret = eval(ctx, code);
        assert(!JS_IsException(ret));
        JS_FreeValue(ctx, ret);
        global = JS_GetGlobalObject(ctx);
        run = JS_GetPropertyStr(ctx, global, "run");
        JS_ComputeMemoryUsage(rt, &stats);
        JS_SetMemoryLimit(rt, (size_t)stats.malloc_size + headroom);
        ret = JS_Call(ctx, run, JS_UNDEFINED, 0, NULL);
        JS_SetMemoryLimit(rt, 0);
        if (JS_IsException(ret)) {
            JSValue e = JS_GetException(ctx);
            /* an out-of-memory failure is an Error object, never the null a catch clause would take */
            assert(JS_IsError(e));
            JS_FreeValue(ctx, e);
            oom_seen = 1;
        }
        JS_FreeValue(ctx, ret);
        JS_FreeValue(ctx, run);
        JS_FreeValue(ctx, global);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
    assert(oom_seen);
}

static void c90aae9a_bind_out_of_memory(void)
{
    static const char code[] =
        "function f() {}\n"
        "function run() { return f.bind(null, 1, 2, 3); }\n"
        "run();\n";
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);
    JSMemoryUsage stats;
    JSValue ret, global, run;
    uint32_t headroom;
    int oom_seen = 0, bound_seen = 0;

    ret = eval(ctx, code);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    global = JS_GetGlobalObject(ctx);
    run = JS_GetPropertyStr(ctx, global, "run");
    for (headroom = 0; headroom < 2048; headroom += 8) {
        JS_ComputeMemoryUsage(rt, &stats);
        JS_SetMemoryLimit(rt, (size_t)stats.malloc_size + headroom);
        ret = JS_Call(ctx, run, JS_UNDEFINED, 0, NULL);
        JS_SetMemoryLimit(rt, 0);
        if (JS_IsException(ret)) {
            JSValue e = JS_GetException(ctx);
            /* an out-of-memory failure is an Error object, never the null a catch clause would take */
            assert(JS_IsError(e));
            JS_FreeValue(ctx, e);
            oom_seen = 1;
        } else {
            assert(JS_IsFunction(ctx, ret));
            bound_seen = 1;
        }
        JS_FreeValue(ctx, ret);
        JS_ResetStopping(rt);
    }
    assert(oom_seen && bound_seen);
    JS_FreeValue(ctx, run);
    JS_FreeValue(ctx, global);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static void cfe59eed_own_property_value_allocation_failure(void)
{
    stored_exception_value(
        "var S = new String('abc'), D = null;\n"
        "function go() { D = null; D = Object.getOwnPropertyDescriptor(S, 1); }\n"
        "function check() { return D !== null && typeof D.value == 'unknown'; }\n");
    stored_exception_value(
        "var B = new BigUint64Array([2n ** 63n]), D = null;\n"
        "function go() { D = null; D = Reflect.getOwnPropertyDescriptor(B, 0); }\n"
        "function check() { return D !== null && typeof D.value == 'unknown'; }\n");
}

static void c1da9ee2_function_name_allocation_failure(void)
{
    stored_exception_value(
        "var F = null;\n"
        "function go() { F = null; F = { 12: function () {} }[12]; }\n"
        "function check() { return F !== null && typeof F.name == 'unknown'; }\n");
    stored_exception_value(
        "var F = null;\n"
        "function go() { F = null; F = { 14: class {} }[14]; }\n"
        "function check() { return F !== null && typeof F.name == 'unknown'; }\n");
    stored_exception_value(
        "var F = null;\n"
        "function go() { F = null; F = { 16() {} }[16]; }\n"
        "function check() { return F !== null && typeof F.name == 'unknown'; }\n");
}

static void cd4a9d4c_exception_value_not_stored(void)
{
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);
    JSValue obj = JS_NewObject(ctx), arr = JS_NewArray(ctx), ret;
    JSAtom atom = JS_NewAtom(ctx, "c");
    JSPropertyEnum *tab;
    uint32_t len;

    assert(JS_SetPropertyStr(ctx, obj, "a", JS_EXCEPTION) < 0);
    assert(JS_DefinePropertyValueStr(ctx, obj, "b", JS_EXCEPTION, JS_PROP_C_W_E) < 0);
    assert(JS_SetProperty(ctx, obj, atom, JS_EXCEPTION) < 0);
    assert(JS_DefinePropertyValue(ctx, obj, atom, JS_EXCEPTION, JS_PROP_C_W_E) < 0);
    assert(JS_SetPropertyUint32(ctx, arr, 0, JS_EXCEPTION) < 0);
    assert(JS_SetPropertyInt64(ctx, arr, 0, JS_EXCEPTION) < 0);
    assert(JS_DefinePropertyValueUint32(ctx, arr, 0, JS_EXCEPTION, JS_PROP_C_W_E) < 0);
    assert(JS_SetPropertyUint32(ctx, obj, 7, JS_EXCEPTION) < 0);
    JS_FreeAtom(ctx, atom);
    ret = JS_GetPropertyStr(ctx, arr, "length");
    assert(JS_VALUE_GET_TAG(ret) == JS_TAG_INT && JS_VALUE_GET_INT(ret) == 0);
    assert(JS_GetOwnPropertyNames(ctx, &tab, &len, obj, JS_GPN_STRING_MASK) == 0);
    assert(len == 0);
    JS_FreePropertyEnum(ctx, tab, len);
    JS_FreeValue(ctx, arr);
    JS_FreeValue(ctx, obj);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* The for-in key of an integer property is allocated per step; a failed allocation must not leave the marker in a variable. */
static void cc416edd_for_in_key_allocation_failure(void)
{
    stored_exception_value(
        "var K = null;\n"
        "function go() { K = null; for (var k in { 12: 1 }) { K = k; } }\n"
        "function check() { return K !== null && typeof K == 'unknown'; }\n");
}

static void cecf8a87_normalize_out_of_memory(void)
{
    static const char code[] =
        "var s = 'e'.repeat(200000), caught = 'none';"
        " try { s.normalize('NFD'); } catch (e) { caught = typeof e; }"
        " caught";
    bool oom_seen = false, done_seen = false;
    size_t limit;

    for (limit = 1200000; limit < 4800000; limit += 40000) {
        JSRuntime *rt = new_runtime();
        JSContext *ctx;
        JSValue ret;

        JS_SetMemoryLimit(rt, limit);
        ctx = JS_NewContext(rt);
        ret = eval(ctx, code);
        JS_SetMemoryLimit(rt, 0);
        /* an out-of-memory error is uncatchable (ADR-0179): the catch clause never runs, so the call ends in an
           error object, or finishes with "none"; "object", "null" or "unknown" mean a catch clause ran */
        if (JS_IsException(ret)) {
            JSValue e = JS_GetException(ctx);
            assert(JS_IsError(e));
            JS_FreeValue(ctx, e);
            oom_seen = true;
        } else {
            const char *str = JS_ToCString(ctx, ret);
            assert(str != NULL);
            assert(!strcmp(str, "none"));
            done_seen = true;
            JS_FreeCString(ctx, str);
        }
        JS_FreeValue(ctx, ret);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
    assert(oom_seen && done_seen);
}

static long eval_with_alloc_failure(const char *src, long fail_at)
{
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSValue ret, e;
    const char *str;
    long requests;

    alloc_failure.requests = 0;
    alloc_failure.fail_at = fail_at;
    alloc_failure.armed = true;
    ret = JS_Eval(ctx, src, strlen(src), "<alloc>", JS_EVAL_TYPE_GLOBAL);
    alloc_failure.armed = false;
    requests = alloc_failure.requests;
    /* an out-of-memory error is uncatchable (quickjs-ng 90aa2c4, ADR-0179): the call ends in an error object, or the
       script finishes with "none". Where the error object itself cannot be allocated the engine throws its
       preallocated uncatchable error (patch 0103), never a null a catch clause would take: a bare null, or a result
       that a catch clause wrote, is not accepted here. */
    if (JS_IsException(ret)) {
        JSValue msg;
        const char *m;
        assert(fail_at);
        e = JS_GetException(ctx);
        assert(JS_IsError(e));
        /* a refused atom throws a plain out-of-memory error, not the backstop's "exception without a value" */
        msg = JS_GetPropertyStr(ctx, e, "message");
        m = JS_ToCString(ctx, msg);
        assert(m && strcmp(m, "exception without a value"));
        JS_FreeCString(ctx, m);
        JS_FreeValue(ctx, msg);
        JS_FreeValue(ctx, e);
    } else {
        str = JS_ToCString(ctx, ret);
        assert(str);
        assert(!strcmp(str, "none"));
        JS_FreeCString(ctx, str);
    }
    JS_FreeValue(ctx, ret);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return requests;
}

static void cae8e980_atom_allocation_failure(void)
{
    static const char script[] =
        "var caught = 'none';\n"
        "try {\n"
        "    var keep = [];\n"
        "    for (var i = 0; i < 600; i++) {\n"
        "        var o = {};\n"
        "        o['k' + i] = i;\n"
        "        keep.push(o);\n"
        "    }\n"
        "} catch (e) {\n"
        "    caught = typeof e;\n"
        "}\n"
        "caught;\n";
    /* A new context holds about 590 atoms. 600 keys, or 300 names and 300 strings, take the atom array through two
       growths and the hash table through one resize, with room to spare; the cost grows with the square of the
       allocations. */
    enum { count = 300 };
    char *src, *p;
    long n, requests;
    int i;

    requests = eval_with_alloc_failure(script, 0);
    for (n = 1; n <= requests; n++)
        eval_with_alloc_failure(script, n);
    /* The runner's heap cap keeps refusing once it is full, so the error object can be the refused allocation: the
       engine then throws the error made at context creation, not null, which a catch clause would receive. Every
       position, with every later request refused too. */
    alloc_failure.span = 1000000;
    for (n = 1; n <= requests; n++)
        eval_with_alloc_failure(script, n);
    alloc_failure.span = 0;
    src = malloc(count * 24 + 64);
    assert(src);
    p = src;
    p += sprintf(p, "var ");
    for (i = 0; i < count; i++)
        p += sprintf(p, "v%d,", i);
    p += sprintf(p, "v;\nvar a = [");
    for (i = 0; i < count; i++)
        p += sprintf(p, "'s%d',", i);
    sprintf(p, "];\n'none';\n");
    requests = eval_with_alloc_failure(src, 0);
    for (n = 1; n <= requests; n++)
        eval_with_alloc_failure(src, n);
    free(src);
}

/* 0039 and 0053: Iterator.zip, Iterator.zipKeyed and Array.fromAsync are bytecode loaded on first use, and the load reads
   atoms and releases its arguments on failure. A single refusal at every allocation of the first use of each must end in
   an error object (never the marker) and leak nothing. The sustained-refusal null case is the cae8e980 cell's. */
static void lazy_builtin_load_allocation_failure(void)
{
    static const char *const scripts[] = {
        "Iterator.zip([[1]]); 'none';",
        "Iterator.zipKeyed({a: [1]}); 'none';",
        "Array.fromAsync([1]); 'none';",
    };
    size_t k;

    for (k = 0; k < countof(scripts); k++) {
        long n, requests = eval_with_alloc_failure(scripts[k], 0);
        assert(requests > 0);
        for (n = 1; n <= requests; n++)
            eval_with_alloc_failure(scripts[k], n);

    }
}

static JSValue return_exception(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv)
{
    return JS_EXCEPTION;
}

static void cfad2647_exception_without_value(void)
{
    static const char *const code[] = {
        "try { fail(); } catch (e) { caught = typeof e; }",
        "try { Reflect.apply(fail, null, []); } catch (e) { caught = typeof e; }",
        "Promise.resolve().then(fail).catch(e => { caught = typeof e; });",
        "(async () => { fail(); })().catch(e => { caught = typeof e; });",
    };
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt), *job_ctx;
    JSValue global, ret, e;
    const char *str;
    int i, r;

    global = JS_GetGlobalObject(ctx);
    JS_SetPropertyStr(ctx, global, "fail", JS_NewCFunction(ctx, return_exception, "fail", 0));
    ret = eval(ctx, "var caught = 'none';");
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    for (i = 0; i < (int)countof(code); i++) {
        ret = eval(ctx, code[i]);
        r = JS_IsException(ret) ? -1 : 0;
        JS_FreeValue(ctx, ret);
        while (r == 0 && JS_IsJobPending(rt))
            r = JS_ExecutePendingJob(rt, &job_ctx) < 0 ? -1 : 0;
        assert(r < 0);
        e = JS_GetException(ctx);
        assert(JS_IsError(e));
        assert(JS_IsUncatchableError(e));
        JS_FreeValue(ctx, e);
        while (JS_IsJobPending(rt)) {
            if (JS_ExecutePendingJob(rt, &job_ctx) < 0)
                JS_FreeValue(job_ctx, JS_GetException(job_ctx));
        }
    }
    ret = JS_GetPropertyStr(ctx, global, "caught");
    str = JS_ToCString(ctx, ret);
    assert(str != NULL);
    assert(!strcmp(str, "none"));
    JS_FreeCString(ctx, str);
    JS_FreeValue(ctx, ret);
    JS_FreeValue(ctx, global);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

typedef struct { const char *name; const char *code; } MarkerCase;

/* each case hands a native that returns JS_EXCEPTION with nothing thrown to a path that turns a failed call into a
 * value for script; rec(tag, v) logs the type of what a handler or catch clause received */
static const MarkerCase marker_cases[] = {
    { "direct", "try { fail(); } catch (e) { rec('direct', e); }" },
    { "reflect", "try { Reflect.apply(fail, null, []); } catch (e) { rec('reflect', e); }" },
    { "reaction", "Promise.resolve(1).then(fail).then(v => rec('reaction-ok', v), e => rec('reaction', e));" },
    { "ctor", "new Promise(fail).then(v => rec('ctor-ok', v), e => rec('ctor', e));" },
    { "try", "Promise.try(fail).then(v => rec('try-ok', v), e => rec('try', e));" },
    { "thenable", "Promise.resolve({ then: fail }).then(v => rec('thenable-ok', v), e => rec('thenable', e));" },
    { "then-getter", "{ const o = {}; Object.defineProperty(o, 'then', { get: fail });"
      " Promise.resolve(o).then(v => rec('getter-ok', v), e => rec('getter', e)); }" },
    { "then-getter-resolver", "{ const o = {}; Object.defineProperty(o, 'then', { get: fail });"
      " new Promise(r => r(o)).then(v => rec('getter2-ok', v), e => rec('getter2', e)); }" },
    { "all", "{ Promise.resolve = fail; Promise.all([1]).then(v => rec('all-ok', v), e => rec('all', e)); }" },
    { "allSettled", "{ Promise.resolve = fail; Promise.allSettled([1]).then(v => rec('allSettled-ok', v), e => rec('allSettled', e)); }" },
    { "any", "{ Promise.resolve = fail; Promise.any([1]).then(v => rec('any-ok', v), e => rec('any', e)); }" },
    { "race", "{ Promise.resolve = fail; Promise.race([1]).then(v => rec('race-ok', v), e => rec('race', e)); }" },
    { "iterator-next", "{ const it = { [Symbol.iterator]() { return { next: fail }; } };"
      " Promise.all(it).then(v => rec('allnext-ok', v), e => rec('allnext', e)); }" },
    { "async-generator-return", "{ const p = Promise.resolve(1); Object.defineProperty(p, 'constructor', { get: fail });"
      " async function* ag() { } ag().return(p).then(v => rec('agret-ok', v), e => rec('agret', e)); }" },
    { "async-generator-yield", "{ const p = Promise.resolve(1); Object.defineProperty(p, 'constructor', { get: fail });"
      " async function* ag() { yield p; } ag().next().then(v => rec('agyield-ok', v), e => rec('agyield', e)); }" },
    { "async-function", "(async () => { fail(); })().then(v => rec('async-ok', v), e => rec('async', e));" },
    /* async-generator resolve path: the end of the body, a yield, a finished generator */
    { "async-generator-resolve-end", "{ Object.defineProperty(Object.prototype, 'then', { get: fail, configurable: true });"
      " async function* ag() { } ag().next(); delete Object.prototype.then; rec('after', 0); }" },
    { "async-generator-resolve-yield", "{ Object.defineProperty(Object.prototype, 'then', { get: fail, configurable: true });"
      " async function* ag() { yield 1; } ag().next(); }" },
    { "async-generator-resolve-finished", "{ async function* ag() { } const g = ag(); g.next();"
      " Object.defineProperty(Object.prototype, 'then', { get: fail, configurable: true }); g.next(); delete Object.prototype.then; rec('after', 0); }" },
};

typedef struct { char seen[512]; int exceptions; int uncatchable; } MarkerRun;

static void note_exception(JSContext *ctx, MarkerRun *m)
{
    JSValue e = JS_GetException(ctx);
    m->exceptions++;
    if (JS_IsUncatchableError(e))
        m->uncatchable++;
    JS_FreeValue(ctx, e);
}

static void run_marker_case(const char *code, MarkerRun *m)
{
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt), *job_ctx;
    JSValue global, ret;
    const char *str;
    int n, k;

    memset(m, 0, sizeof(*m));
    global = JS_GetGlobalObject(ctx);
    JS_SetPropertyStr(ctx, global, "fail", JS_NewCFunction(ctx, return_exception, "fail", 0));
    ret = eval(ctx, "var seen = []; function rec(t, v) { seen.push(t + ':' + typeof v); }");
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    ret = eval(ctx, code);
    if (JS_IsException(ret))
        note_exception(ctx, m);
    JS_FreeValue(ctx, ret);
    for (n = 0; n < 1000; n++) {
        k = JS_ExecutePendingJob(rt, &job_ctx);
        if (k == 0)
            break;
        if (k < 0)
            note_exception(job_ctx, m);
    }
    ret = eval(ctx, "seen.join()");
    str = JS_ToCString(ctx, ret);
    assert(str != NULL);
    snprintf(m->seen, sizeof(m->seen), "%s", str);
    JS_FreeCString(ctx, str);
    JS_FreeValue(ctx, ret);
    JS_FreeValue(ctx, global);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* what a handler or catch clause received is never the engine's internal marker (typeof "unknown") */
static void cfad2647_marker_never_reaches_a_handler(void)
{
    MarkerRun m;
    size_t i;
    for (i = 0; i < countof(marker_cases); i++) {
        run_marker_case(marker_cases[i].code, &m);
        if (strstr(m.seen, ":unknown")) {
            fprintf(stderr, "case %s: a handler received the marker (%s)\n", marker_cases[i].name, m.seen);
            exit(1);
        }
    }
}

/* the error is uncatchable: the paths below stop on it instead of delivering it to a handler, so no script runs
 * from the native that failed. The generator entries that hand a promise's constructor getter to return() or yield
 * still deliver it, as an error object, which the cell above covers. */
static void cfad2647_uncatchable_error_runs_no_handler(void)
{
    static const char *const stopping[] = {
        "direct", "reflect", "reaction", "ctor", "try", "thenable", "then-getter", "then-getter-resolver",
        "all", "allSettled", "any", "race", "iterator-next", "async-function",
        "async-generator-resolve-end", "async-generator-resolve-yield", "async-generator-resolve-finished",
    };
    MarkerRun m;
    size_t i, j;
    for (i = 0; i < countof(marker_cases); i++) {
        for (j = 0; j < countof(stopping); j++)
            if (!strcmp(stopping[j], marker_cases[i].name))
                break;
        if (j == countof(stopping))
            continue;
        run_marker_case(marker_cases[i].code, &m);
        if (m.seen[0] || !m.uncatchable) {
            fprintf(stderr, "case %s: handlers ran (%s) or no uncatchable error surfaced (%d of %d)\n",
                    marker_cases[i].name, m.seen, m.uncatchable, m.exceptions);
            exit(1);
        }
    }
}

/* an allocation that fails while compiling an eval'd source ends in the out of memory error (uncatchable since
 * quickjs-ng 90aa2c4), never in "exception without a value" (the compile returned nothing thrown) or the bare marker */
static void c4d92d1a_eval_failure_is_out_of_memory(void)
{
    static const char *const sources[] = {
        "function f(a) { class K { m() { return a; } } return new K().m(); } f(1);",
        "var o = { a: 1, b: [1, 2, 3], c: () => 2 }; o.c();",
        "label: { let q = 1; for (let i = 0; i < 2; i++) { q += i; } } try { throw 1; } catch (e) { e; }",
        "switch (3) { case 1: break; default: break; } /(?<n>a)\\k<n>/.exec('aa');",
    };
    size_t s;
    long n, requests;
    for (s = 0; s < countof(sources); s++) {
        requests = compile_with_alloc_failure(sources[s], JS_EVAL_TYPE_GLOBAL, 0);
        for (n = 1; n <= requests; n++) {
            JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
            JSContext *ctx = JS_NewContext(rt);
            JSValue ret, e, msg;
            const char *str;

            alloc_failure.requests = 0;
            alloc_failure.fail_at = n;
            alloc_failure.armed = true;
            ret = JS_Eval(ctx, sources[s], strlen(sources[s]), "<alloc>", JS_EVAL_TYPE_GLOBAL);
            alloc_failure.armed = false;
            if (JS_IsException(ret)) {
                e = JS_GetException(ctx);
                if (JS_IsError(e)) {
                    msg = JS_GetPropertyStr(ctx, e, "message");
                    str = JS_ToCString(ctx, msg);
                    if (!str || strcmp(str, "out of memory")) {
                        fprintf(stderr, "source %zu, failure %ld: %s\n", s, n, str ? str : "(no message)");
                        exit(1);
                    }
                    JS_FreeCString(ctx, str);
                    JS_FreeValue(ctx, msg);
                } else if (!JS_IsNull(e)) {
                    fprintf(stderr, "source %zu, failure %ld: the exception is not an error (tag %d)\n", s, n, (int)JS_VALUE_GET_TAG(e));
                    exit(1);
                }
                JS_FreeValue(ctx, e);
            }
            JS_FreeValue(ctx, ret);
            JS_FreeContext(ctx);
            JS_FreeRuntime(rt);
        }
    }
}

static struct { JSContext *ctx; int depth; int calls; bool nested; } finalizer_alloc;

static void finalizer_alloc_finalizer(JSRuntime *rt, JSValueConst val)
{
    finalizer_alloc.calls++;
    if (finalizer_alloc.depth++)
        finalizer_alloc.nested = true;
    else if (finalizer_alloc.ctx)
        JS_FreeValue(finalizer_alloc.ctx, JS_NewObject(finalizer_alloc.ctx));
    finalizer_alloc.depth--;
}

/* Reading the pending exception when none is pending (build_backtrace saves it around the stack trace limit) must not
 * make one up: an error built by the Error constructor, Error.captureStackTrace or JS_NewError leaves nothing pending. */
static void cfad2647_building_an_error_leaves_nothing_pending(void)
{
    static const char *const sources[] = {
        "new Error('x')", "Error.captureStackTrace({})", "new TypeError('x', { cause: 1 })",
    };
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);
    JSValue ret;
    size_t i;
    for (i = 0; i < countof(sources); i++) {
        ret = eval(ctx, sources[i]);
        assert(!JS_IsException(ret));
        JS_FreeValue(ctx, ret);
        assert(!JS_HasException(ctx));
    }
    ret = JS_NewError(ctx);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    assert(!JS_HasException(ctx));
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* what runs after an error was built is ordinary script: eval, new Function and a caught parse failure */
static void cfad2647_script_runs_after_an_error_is_built(void)
{
    static const char *const sources[] = {
        "var a = new Error('x'); eval('1+1') === 2",
        "var b = new Error('x'); new Function('return 7')() === 7",
        "var c = new Error('x'); try { JSON.parse('{'); false } catch (e) { e instanceof SyntaxError }",
        "var d = new Error('x'); try { null.x; false } catch (e) { e instanceof TypeError }",
        "Error.captureStackTrace({}); try { eval('('); false } catch (e) { e instanceof SyntaxError }",
    };
    size_t i;
    for (i = 0; i < countof(sources); i++) {
        JSRuntime *rt = new_runtime();
        JSContext *ctx = JS_NewContext(rt);
        JSValue ret = eval(ctx, sources[i]);
        if (JS_IsException(ret) || JS_ToBool(ctx, ret) != 1) {
            fprintf(stderr, "source %zu: ended or answered wrongly: %s\n", i, sources[i]);
            exit(1);
        }
        JS_FreeValue(ctx, ret);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
}

static void c81226e0_finalizer_allocation_runs_no_gc(void)
{
    JSClassDef def = (JSClassDef){ .class_name = "FinalizerAlloc", .finalizer = finalizer_alloc_finalizer };
    JSClassID class_id = 0;
    JSValue obj[3];
    JSRuntime *rt;
    JSContext *ctx;
    int i;

    rt = new_runtime();
    ctx = JS_NewContext(rt);
    JS_NewClassID(rt, &class_id);
    assert(0 == JS_NewClass(rt, class_id, &def));
    JS_SetGCThreshold(rt, (size_t)-1);
    for (i = 0; i < 3; i++) {
        obj[i] = JS_NewObjectClass(ctx, class_id);
        assert(JS_IsObject(obj[i]));
    }
    for (i = 1; i < 3; i++) {
        JS_SetPropertyStr(ctx, obj[i], "self", JS_DupValue(ctx, obj[i]));
        JS_FreeValue(ctx, obj[i]);
    }
    memset(&finalizer_alloc, 0, sizeof(finalizer_alloc));
    finalizer_alloc.ctx = ctx;
    JS_SetGCThreshold(rt, 0);
    JS_FreeValue(ctx, obj[0]);
    assert(finalizer_alloc.calls == 1 && !finalizer_alloc.nested);
    JS_RunGC(rt);
    assert(finalizer_alloc.calls == 3 && !finalizer_alloc.nested);
    finalizer_alloc.ctx = NULL;
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* Counts the blocks the allocator still holds, so a leak is an assert on the count and not only on the engine's own
 * teardown check. The count is shared by the four teardown-leak cells below. */
static long live_blocks;

static void *live_blocks_calloc(void *opaque, size_t count, size_t size)
{
    void *ptr = alloc_failure_calloc(opaque, count, size);
    if (ptr) live_blocks++;
    return ptr;
}
static void *live_blocks_malloc(void *opaque, size_t size)
{
    void *ptr = alloc_failure_malloc(opaque, size);
    if (ptr) live_blocks++;
    return ptr;
}
static void live_blocks_free(void *opaque, void *ptr)
{
    if (ptr) live_blocks--;
    alloc_failure_free(opaque, ptr);
}
static void *live_blocks_realloc(void *opaque, void *ptr, size_t size)
{
    void *ret = alloc_failure_realloc(opaque, ptr, size);
    if (!ptr && ret) live_blocks++;
    return ret;
}
static const JSMallocFunctions live_blocks_mf = {
    live_blocks_calloc, live_blocks_malloc, live_blocks_free, live_blocks_realloc, alloc_failure_usable_size,
};

/* A symbol is not a collected object, so the value of an entry it keys is a counted reference the final collection
 * never sees; the heap of the runtime has to be gone after JS_FreeRuntime anyway. */
static void cd128cac_weak_map_symbol_key_teardown(void)
{
    static const char *const codes[] = {
        "var big = new Uint8Array(1 << 16); var s = Symbol('key'); var wm = new WeakMap(); wm.set(s, {});",
        "var big = new Uint8Array(1 << 16); var wm = new WeakMap(); wm.set(Symbol.iterator, [big]);",
        "var big = new Uint8Array(1 << 16); var wm = new WeakMap();\n"
        "(function () { var s = Symbol('own'); wm.set(s, { s, big }); })();",
        "var big = new Uint8Array(1 << 16); var s = Symbol('all');\n"
        "var wm = new WeakMap(), ws = new WeakSet(), ref = new WeakRef(s);\n"
        "var fr = new FinalizationRegistry(function () {});\n"
        "wm.set(s, { ref, fr, wm, ws }); ws.add(s);\n"
        "fr.register(s, { wm }, s); fr.register(s, ref);\n"
        "wm.set(wm, s); wm.set(Symbol('gone'), big);",
    };
    size_t i;

    for (i = 0; i < countof(codes); i++) {
        JSRuntime *rt = JS_NewRuntime2(&live_blocks_mf, NULL);
        JSContext *ctx = JS_NewContext(rt);
        JSValue ret = eval(ctx, codes[i]);
        assert(!JS_IsException(ret));
        JS_FreeValue(ctx, ret);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
        if (live_blocks != 0) {
            fprintf(stderr, "source %zu: %ld blocks left after JS_FreeRuntime\n", i, live_blocks);
            exit(1);
        }
    }
}

/* Calls f(arg) with only `headroom` bytes left under the memory limit, then tears the runtime down: a reference a
 * failed call leaked keeps the realm and with it every large block. Answers whether the call threw. */
static bool call_at_memory_limit(const char *setup, const char *arg, size_t headroom)
{
    JSRuntime *rt = JS_NewRuntime2(&live_blocks_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSValue global_object, func, argv, ret;
    JSMemoryUsage stats;
    bool failed;

    ret = eval(ctx, setup);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    global_object = JS_GetGlobalObject(ctx);
    func = JS_GetPropertyStr(ctx, global_object, "f");
    assert(JS_IsFunction(ctx, func));
    argv = JS_NewString(ctx, arg);
    JS_RunGC(rt);
    JS_ComputeMemoryUsage(rt, &stats);
    JS_SetMemoryLimit(rt, (size_t)stats.malloc_size + headroom);
    ret = JS_Call(ctx, func, JS_UNDEFINED, 1, (JSValueConst *)&argv);
    JS_SetMemoryLimit(rt, 0);
    failed = JS_IsException(ret) || JS_HasException(ctx);
    if (failed)
        JS_FreeValue(ctx, JS_GetException(ctx));
    JS_FreeValue(ctx, ret);
    JS_FreeValue(ctx, argv);
    JS_FreeValue(ctx, func);
    JS_FreeValue(ctx, global_object);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    if (live_blocks != 0) {
        fprintf(stderr, "headroom %zu: %ld blocks left after JS_FreeRuntime\n", headroom, live_blocks);
        exit(1);
    }
    return failed;
}

/* Sweeps the headroom so some calls run out of memory mid-way and some finish; a sweep that never did both has missed
 * the window the cell is about. */
static void sweep_headroom(const char *setup, const char *arg, size_t to, size_t step)
{
    size_t headroom;
    bool done = false, failed = false;

    for (headroom = 0; headroom < to; headroom += step) {
        if (call_at_memory_limit(setup, arg, headroom))
            failed = true;
        else
            done = true;
    }
    assert(failed && done);
}

/* the new prototype's reference is taken before the shape is cloned; a refused clone must release it */
static void cc35fdd9_set_prototype_out_of_memory(void)
{
    static const char setup[] =
        "function mk() { var o = {}; for (var i = 0; i < 150; i++) o['p' + i] = i; return o; }\n"
        "var a = mk(), b = mk(), proto = { tag: 1 };\n"
        "function f() { Object.setPrototypeOf(a, proto); }\n";
    /* a and b share their shape: a new prototype for a clones it first */
    sweep_headroom(setup, "", 16 * 1024, 256);
}

/* allSettled can fail at every element, any only where its array of errors grows */
static void c397b59c_promise_combinator_out_of_memory(void)
{
    static const char setup[] =
        "var items = [];\n"
        "for (var i = 0; i < 64; i++) items.push(Promise.resolve(i));\n"
        "function f(name) { Promise[name](items); }\n";
    sweep_headroom(setup, "allSettled", 64 * 1024, 192);
    sweep_headroom(setup, "any", 64 * 1024, 48);
}

/* Object.prototype.toString is created on first use, here by the lookup of the assignment; the function being
 * assigned is owned by the assignment and must be released when that lookup fails */
static void c397dc5f_set_property_lazy_prototype_out_of_memory(void)
{
    static const char setup[] =
        "function X() {}\n"
        "X.prototype;\n"
        "function f() { X.prototype.toString = function () {}; }\n";
    sweep_headroom(setup, "", 2048, 16);
}

/* freeing a WeakMap whose values are symbols that are also its keys: a value's last reference to a symbol resets
 * the map's records keyed by it, so the finalizer must drop every weak reference before it frees any value
 * (quickjs-ng#1844) */
static void cng1844_weak_map_symbol_values_finalizer(void)
{
    static const char *const codes[] = {
        "(function () { var o = {}; var m = new WeakMap(), b = Symbol('b');\n"
        "  m.set(o, b); m.set(b, 1); b = undefined; m = undefined; })();",
        "(function () { var o = {}; var m = new WeakMap(), a = Symbol('a'), b = Symbol('b'), c = Symbol('c');\n"
        "  m.set(o, a); m.set(a, b); m.set(b, c); m.set(c, 1); a = b = c = undefined; m = undefined; })();",
        "var m = new WeakMap(); var a = Symbol('a'), b = Symbol('b'); m.set(a, b); m.set(b, a);",
    };
    size_t i;
    for (i = 0; i < countof(codes); i++) {
        JSRuntime *rt = new_runtime();
        JSContext *ctx = JS_NewContext(rt);
        JSValue ret = eval(ctx, codes[i]);
        assert(!JS_IsException(ret));
        JS_FreeValue(ctx, ret);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
}

/* These cells check the parts of the memory-limit and parser patches that a pristine engine does not carry (or only
 * partly carry), so a re-vendor that drops one as "upstream" is caught by a run and not by a reading. A cell that is red
 * on a pristine engine (QJS_SRC pointing at one) and green on the patched one proves its patch; a cell that is green on both
 * says so in its own comment and only guards against a regression. */

typedef struct { char *buf; size_t len, cap; } Src;

static void src_add(Src *s, const char *fmt, ...)
{
    va_list ap;
    int n;

    va_start(ap, fmt);
    n = vsnprintf(NULL, 0, fmt, ap);
    va_end(ap);
    assert(n >= 0);
    if (s->len + (size_t)n + 1 > s->cap) {
        s->cap = (s->len + (size_t)n + 1) * 2;
        s->buf = realloc(s->buf, s->cap);
        assert(s->buf);
    }
    va_start(ap, fmt);
    vsnprintf(s->buf + s->len, s->cap - s->len, fmt, ap);
    va_end(ap);
    s->len += (size_t)n;
}

/* names: prefix0..prefix(n-1), comma separated */
static void src_names(Src *s, const char *prefix, int n)
{
    int i;
    for (i = 0; i < n; i++)
        src_add(s, i ? ",%s%d" : "%s%d", prefix, i);
}

/* the source must be refused at compile time, with an exception and no memory fault */
static void compile_is_refused(const char *what, const char *src, int eval_type)
{
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);
    JSValue ret = JS_Eval(ctx, src, strlen(src), "<b1>", eval_type | JS_EVAL_FLAG_COMPILE_ONLY);

    if (!JS_IsException(ret)) {
        fprintf(stderr, "%s: the source was accepted\n", what);
        exit(1);
    }
    JS_FreeValue(ctx, JS_GetException(ctx));
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* the source is run and must end in an exception whose message holds `expect`, with no memory fault; an exception from
 * the outer script (a SyntaxError that never reached the code under test) does not hold it */
static void run_is_refused(const char *what, const char *src, const char *expect)
{
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);
    JSValue ret = eval(ctx, src), e, m;
    const char *msg;

    if (!JS_IsException(ret)) {
        fprintf(stderr, "%s: the source ran to the end\n", what);
        exit(1);
    }
    e = JS_GetException(ctx);
    m = JS_GetPropertyStr(ctx, e, "message");
    msg = JS_ToCString(ctx, m);
    if (!msg || !strstr(msg, expect)) {
        fprintf(stderr, "%s: the exception is %s, expected one naming \"%s\"\n", what, msg ? msg : "?", expect);
        exit(1);
    }
    JS_FreeCString(ctx, msg);
    JS_FreeValue(ctx, m);
    JS_FreeValue(ctx, e);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* 0046: a function inside direct-eval code assigns the enclosing functions' variables, which the eval function holds in
 * its own closure table, and its own closure table (16-bit, 65535) runs out part-way. The lookup for the variable that
 * did not fit gets a refusal (-1) from the table and must fail the compile; reading the table at that index is a read
 * before the start of an array. The first 30000 names are the eval code's own locals, the next 60000 are taken from the
 * closure of the eval function, so the refusal comes on one of those. The pristine engine refuses this one too, so it only guards. */
static void closure_variable_limit_in_a_function_inside_eval(void)
{
    enum { OUTER = 30000, INNER = 30000 };
    Src eval_src = {0}, s = {0};
    int i;

    src_add(&eval_src, "\"use strict\"; var ");
    src_names(&eval_src, "e", INNER);
    src_add(&eval_src, "; function inner(){ ");
    for (i = 0; i < INNER; i++)
        src_add(&eval_src, "e%d=1;", i);
    for (i = 0; i < OUTER; i++)
        src_add(&eval_src, "a%d=1;", i);
    for (i = 0; i < OUTER; i++)
        src_add(&eval_src, "b%d=1;", i);
    src_add(&eval_src, " } inner;");

    src_add(&s, "function A(){ var ");
    src_names(&s, "a", OUTER);
    src_add(&s, ";\n function B(){ var ");
    src_names(&s, "b", OUTER);
    src_add(&s, ";\n return eval('%s'); } return B; }\nA()();\n", eval_src.buf);
    run_is_refused("function inside eval", s.buf, "too many closure variables");
    free(eval_src.buf);
    free(s.buf);
}

/* 0046: the same lookups with the closure table failing to grow instead of reaching its limit, at every allocation of the
 * run in turn. A refused growth must fail the compile, not leave the lookup indexing the table with the refusal. */
static void closure_table_growth_refused_in_a_function_inside_eval(void)
{
    Src s = {0};
    long n, requests;
    int i;

    src_add(&s, "var r = 'none'; try { (function A(){ var ");
    src_names(&s, "a", 24);
    src_add(&s, "; return function B(){ var ");
    src_names(&s, "b", 24);
    src_add(&s, "; return eval('\"use strict\"; function inner(){ ");
    for (i = 0; i < 24; i++)
        src_add(&s, "a%d=1;b%d=1;", i, i);
    src_add(&s, " } inner;'); }; })()(); } catch (e) {}\nr;\n");
    requests = eval_with_alloc_failure(s.buf, 0);
    assert(requests > 0);
    for (n = 1; n <= requests; n++)
        eval_with_alloc_failure(s.buf, n);
    free(s.buf);
}

/* 0047: a variable table that fails to grow while a function keeps declaring. The sweep fails each allocation of the
 * compile in turn, so one of them is the growth of the hash table of a function that has many variables; the later
 * declarations of that function (more vars, and the on-demand arguments, this, new.target and function name) must find
 * the table and the count agree. */
static void variable_table_growth_refused_then_more_declarations(void)
{
    Src s = {0};
    int i;

    src_add(&s, "(function g(a, b) { var ");
    src_names(&s, "v", 90);
    src_add(&s, ";\n");
    for (i = 0; i < 40; i++)
        src_add(&s, "let l%d = %d; { let m%d = l%d; }\n", i, i, i, i);
    src_add(&s, "return [g, arguments, this, new.target, a, b]; })");
    sweep_compile(s.buf, JS_EVAL_TYPE_GLOBAL);
    free(s.buf);
}

/* 0047: a function that already has 65535 parameters gets a destructuring parameter, which needs one more slot. The
 * parser must fail there and return no function. A guard: the pristine engine refuses this one too. */
static void destructured_parameter_without_a_slot(void)
{
    Src s = {0};

    src_add(&s, "function f(");
    src_names(&s, "p", 65535);
    src_add(&s, ", {q}) { return q; }");
    compile_is_refused("65536th parameter", s.buf, JS_EVAL_TYPE_GLOBAL);
    free(s.buf);
}

/* 0045: `await using` where the function cannot await must fail to compile or end in a plain error, never reach the generator
 * exit of a normal function. Guard only: the pristine parser refuses every source here, so the runtime check is not reachable. */
static void suspending_opcode_in_a_normal_function(void)
{
    static const char *sources[] = {
        "class C { static { for (await using x of [{ [Symbol.asyncDispose]() {} }]) { (() => x)(); } } }",
        "class C { static { for (await using x in { a: 1 }) { (() => x)(); } } }",
        "class C { static { await using x = { [Symbol.asyncDispose]() {} }; (() => x)(); } }",
        "class C { static { { await using x = { [Symbol.asyncDispose]() {} }; (() => x)(); } } }",
        "class C { static { for (await using x = null; ; ) { (() => x)(); break; } } }",
        "class C { static { switch (1) { case 1: await using x = null; (() => x)(); } } }",
    };
    size_t i;

    for (i = 0; i < countof(sources); i++) {
        JSRuntime *rt = new_runtime();
        JSContext *ctx = JS_NewContext(rt);
        JSContext *pctx;
        JSValue ret = eval(ctx, sources[i]);

        if (JS_IsException(ret))
            JS_FreeValue(ctx, JS_GetException(ctx));
        JS_FreeValue(ctx, ret);
        while (JS_ExecutePendingJob(rt, &pctx) > 0)
            ;
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
}

/* 0042: the closure that resumes an async generator's awaited return() must act only in the state that registered it; the
 * sweep fails each allocation of the run in turn. Guard only: the pristine engine passes it, the closure is hidden from script. */
static long async_generator_run(const char *script, long fail_at)
{
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSContext *pctx;
    JSValue ret;
    long requests;
    int guard = 0;

    /* the script is compiled before the allocator is armed: this cell is about the generator, not the parser */
    ret = JS_Eval(ctx, script, strlen(script), "<generator>", JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_COMPILE_ONLY);
    assert(!JS_IsException(ret));
    alloc_failure.requests = 0;
    alloc_failure.fail_at = fail_at;
    alloc_failure.armed = true;
    ret = JS_EvalFunction(ctx, ret);
    if (JS_IsException(ret))
        JS_FreeValue(ctx, JS_GetException(ctx));
    JS_FreeValue(ctx, ret);
    while (JS_ExecutePendingJob(rt, &pctx) != 0 && ++guard < 100000) {
        if (JS_HasException(ctx))
            JS_FreeValue(ctx, JS_GetException(ctx));
    }
    alloc_failure.armed = false;
    requests = alloc_failure.requests;
    assert(guard < 100000);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return requests;
}

static void async_generator_return_state(void)
{
    /* the five requests of one generator, in the states of the specification: suspended at a yield, then completed,
     * with a thenable, a resolved promise and a rejected promise awaited by return() */
    static const char *queue =
        "async function* g() { try { yield 1; yield 2; } finally { } }\n"
        "var it = g();\n"
        "it.next();\n"
        "it.return({ then: undefined }).then(v => { }, e => { });\n"
        "it.next();\n"
        "it.return(Promise.resolve(9)).then(v => { }, e => { });\n"
        "it.return(Promise.reject(new Error('x'))).then(v => { }, e => { });\n";
    long n, requests = async_generator_run(queue, 0);

    assert(requests > 0);
    for (n = 1; n <= requests; n++)
        async_generator_run(queue, n);
}

/* A string reaches the in-place branch of concatenation only as a temporary with one reference and room after its last
 * character. The ASan build's malloc reports exactly the requested size, so these cells run on an allocator that rounds
 * every block up to 64 bytes and reports the rounded size, and each script appends to the value a function returns after
 * using it as a key. (The runner's own counting allocator reports the exact size too, so the Rust cells cannot reach it.) */
typedef struct { size_t size; size_t reserved; } SlackHeader;

static void *slack_malloc(void *opaque, size_t size)
{
    size_t rounded = (size + 63) & ~(size_t)63;
    SlackHeader *h = malloc(sizeof(*h) + rounded);

    if (!h) return NULL;
    h->size = rounded;
    return h + 1;
}
static void *slack_calloc(void *opaque, size_t count, size_t size)
{
    void *p = slack_malloc(opaque, count * size);
    if (p) memset(p, 0, count * size);
    return p;
}
static void slack_free(void *opaque, void *ptr)
{
    if (ptr) free((SlackHeader *)ptr - 1);
}
static void *slack_realloc(void *opaque, void *ptr, size_t size)
{
    SlackHeader *h = ptr ? (SlackHeader *)ptr - 1 : NULL;
    void *p;

    if (h && size <= h->size) return ptr;
    p = slack_malloc(opaque, size);
    if (p && h) {
        memcpy(p, ptr, h->size);
        free(h);
    }
    return p;
}
static size_t slack_usable_size(const void *ptr)
{
    return ptr ? ((const SlackHeader *)ptr - 1)->size : 0;
}
static const JSMallocFunctions slack_mf = {
    slack_calloc, slack_malloc, slack_free, slack_realloc, slack_usable_size,
};

static void script_answers_ok(const char *what, const char *script)
{
    JSRuntime *rt = JS_NewRuntime2(&slack_mf, NULL);
    JSContext *ctx;
    JSValue ret;
    const char *s;

    assert(rt);
    JS_SetDumpFlags(rt, JS_ABORT_ON_LEAKS);
    ctx = JS_NewContext(rt);
    ret = eval(ctx, script);
    assert(!JS_IsException(ret));
    s = JS_ToCString(ctx, ret);
    if (!s || strcmp(s, "ok")) {
        fprintf(stderr, "%s: %s\n", what, s ? s : "?");
        exit(1);
    }
    JS_FreeCString(ctx, s);
    JS_FreeValue(ctx, ret);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* A string that became a property name (an atom) is never appended to in place: the atom table finds it by its
 * characters, so the key and its old characters would name different properties. A guard: the engine refuses the append
 * to an atom by its atom type, and no other form of it was found to break. */
static void atom_string_is_not_appended_in_place(void)
{
    script_answers_ok("append to an atom",
        "(function () { var bad = [];\n"
        "  for (var L = 1; L <= 96; L++) {\n"
        "    var o = {};\n"
        "    var named = function () { var t = 'y'.repeat(L); o[t] = 'v'; return t; };\n"
        "    var u = named() + 'b';\n"
        "    if (o[u] !== undefined) bad.push('new ' + L);\n"
        "    o[u] = 'w';\n"
        "    var keys = Object.keys(o);\n"
        "    if (keys.length !== 2 || keys[0] !== 'y'.repeat(L) || keys[1] !== 'y'.repeat(L) + 'b') bad.push('keys ' + L);\n"
        "    if (o['y'.repeat(L)] !== 'v') bad.push('old ' + L);\n"
        "    if (o['y'.repeat(L) + 'b'] !== 'w') bad.push('lookup ' + L);\n"
        "  }\n"
        "  return bad.length ? bad.join() : 'ok'; })()");
}

/* A key hashed while its string is the only reference, then appended to in place, is looked up by its new characters.
 * Fails if the cached hash is not cleared before an in-place append. */
static void hashed_key_appended_in_place_answers_for_old_and_new_contents(void)
{
    script_answers_ok("append to a hashed key",
        "(function () { var bad = [];\n"
        "  for (var L = 1; L <= 96; L++) {\n"
        "    var m = new Map(), st = new Set();\n"
        "    var hashed = function () { var t = 'x'.repeat(L); m.get(t); st.has(t); return t; };\n"
        "    m.set('x'.repeat(L), 'old'); m.set('x'.repeat(L) + 'b', 'new'); st.add('x'.repeat(L) + 'b');\n"
        "    var u = hashed() + 'b';\n"
        "    if (m.get(u) !== 'new') bad.push('map ' + L);\n"
        "    if (!st.has(u)) bad.push('set ' + L);\n"
        "    if (m.get('x'.repeat(L)) !== 'old') bad.push('old ' + L);\n"
        "  }\n"
        "  return bad.length ? bad.join() : 'ok'; })()");
}

/* A compile that lost an allocation never returns a function while an exception is pending. Two failures in a row
 * leave no room for the out of memory error's own object, so null is thrown and the pending value is not an
 * uncatchable error: the check after js_create_function must fail the compile on any pending exception (patch 0065). */
static void compile_that_lost_allocations_returns_no_function(void)
{
    char big[16384];
    size_t n = 0;
    const char *const sources[] = {
        big,
        "function f(a) { class K { m() { return a; } } return new K().m(); } f(1);",
    };
    size_t s;
    long at, requests;
    int line;

    n += snprintf(big + n, sizeof(big) - n, "function f(){ var a = 0;\n");
    for (line = 0; line < 300; line++)
        n += snprintf(big + n, sizeof(big) - n, "a = a + %d;\n", line & 7);
    snprintf(big + n, sizeof(big) - n, "return a; }\n");
    for (s = 0; s < countof(sources); s++) {
        requests = compile_with_alloc_failure(sources[s], JS_EVAL_TYPE_GLOBAL, 0);
        for (at = 1; at <= requests; at++) {
            JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
            JSContext *ctx = JS_NewContext(rt);
            JSValue ret;

            alloc_failure.requests = 0;
            alloc_failure.fail_at = at;
            alloc_failure.span = 2;
            alloc_failure.armed = true;
            ret = JS_Eval(ctx, sources[s], strlen(sources[s]), "<alloc>", JS_EVAL_TYPE_GLOBAL | JS_EVAL_FLAG_COMPILE_ONLY);
            alloc_failure.armed = false;
            alloc_failure.span = 0;
            if (!JS_IsException(ret) && JS_HasException(ctx)) {
                fprintf(stderr, "source %zu, failures at %ld and %ld: the compile returned a function with an exception pending\n",
                        s, at, at + 1);
                exit(1);
            }
            if (JS_IsException(ret))
                JS_FreeValue(ctx, JS_GetException(ctx));
            JS_FreeValue(ctx, ret);
            JS_FreeContext(ctx);
            JS_FreeRuntime(rt);
        }
    }
}

/* Whether the runtime met a refused allocation (ADR-0179 D9); declared in no header. */
bool JS_HasHeapRefused(JSRuntime *rt);

/* A refused growth of the atom hash table fails the atom that needed it. The growth used to be ignored, so the atom was
 * made and the opcode that asked for it went on: straight-line bytecode ran after the refusal. The refusal is recorded
 * and its error is uncatchable, so the call ends in the memory limit. */
static void atom_hash_growth_refused_fails_the_atom(void)
{
    enum { MAX = 60000 };
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSAtom *atoms = calloc(MAX, sizeof(*atoms));
    char name[32];
    int n, made = 0;

    assert(atoms);
    alloc_failure.min_calloc_size = 50000; /* the 16384-entry table, 64 KiB, is the first zeroed request this large */
    alloc_failure.armed = true;
    for (n = 0; n < MAX; n++) {
        snprintf(name, sizeof(name), "atomgrowth%d", n);
        atoms[n] = JS_NewAtom(ctx, name);
        if (atoms[n] == JS_ATOM_NULL)
            break;
        made++;
    }
    alloc_failure.armed = false;
    alloc_failure.min_calloc_size = 0;
    assert(n < MAX); /* an ignored refusal makes every atom */
    assert(JS_HasHeapRefused(rt));
    JS_FreeValue(ctx, JS_GetException(ctx));
    JS_ResetStopping(rt);
    for (n = 0; n < made; n++)
        JS_FreeAtom(ctx, atoms[n]);
    free(atoms);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* The same for the shape hash table: an object whose prototype has no shape yet needs a new one, and a refused growth of
 * the table fails that object instead of being ignored. */
static void shape_hash_growth_refused_fails_the_object(void)
{
    enum { MAX = 30000 };
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSValue *keep = calloc(MAX, sizeof(*keep));
    JSValue exc;
    int n, made = 0;
    bool failed = false;

    assert(keep);
    alloc_failure.min_calloc_size = 50000; /* the 8192-entry table, 64 KiB, is the first zeroed request this large */
    alloc_failure.armed = true;
    for (n = 0; n < MAX; n++) {
        JSValue proto = JS_NewObject(ctx);
        JSValue o = JS_NewObjectProtoClass(ctx, proto, 1 /* JS_CLASS_OBJECT, private */);
        JS_FreeValue(ctx, proto);
        if (JS_IsException(o)) {
            failed = true;
            break;
        }
        keep[made++] = o;
    }
    alloc_failure.armed = false;
    alloc_failure.min_calloc_size = 0;
    assert(failed); /* an ignored refusal creates every object */
    assert(JS_HasHeapRefused(rt));
    exc = JS_GetException(ctx);
    assert(JS_IsUncatchableError(exc));
    JS_FreeValue(ctx, exc);
    JS_ResetStopping(rt);
    for (n = 0; n < made; n++)
        JS_FreeValue(ctx, keep[n]);
    free(keep);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* Runs `call` on a context set up by `setup`, with the allocator refusing the n-th request of the call for every n up to
 * `requests`, and returns how many of those runs met a refusal and left the global `phase` at 5: the script's last
 * statement, which only an opcode that ignored the refusal lets it reach. */
static int refused_runs_that_ran_on(const char *setup, const char *call, long requests, int *refusing)
{
    long n;
    int ran_on = 0;

    *refusing = 0;
    for (n = 1; n <= requests; n++) {
        JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
        JSContext *ctx = JS_NewContext(rt);
        JSValue ret = eval(ctx, setup), global, phase;
        int32_t value = 0;

        assert(!JS_IsException(ret));
        JS_FreeValue(ctx, ret);
        alloc_failure.requests = 0;
        alloc_failure.fail_at = n;
        alloc_failure.span = 0;
        alloc_failure.armed = true;
        ret = eval(ctx, call);
        alloc_failure.armed = false;
        if (JS_IsException(ret))
            JS_FreeValue(ctx, JS_GetException(ctx));
        JS_FreeValue(ctx, ret);
        if (JS_HasHeapRefused(rt)) {
            (*refusing)++;
            global = JS_GetGlobalObject(ctx);
            phase = JS_GetPropertyStr(ctx, global, "phase");
            JS_ToInt32(ctx, &value, phase);
            JS_FreeValue(ctx, phase);
            JS_FreeValue(ctx, global);
            if (value == 5)
                ran_on++;
        }
        JS_ResetStopping(rt);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
    return ran_on;
}

/* delete_property compacts the shape once enough properties are gone. A refused compaction fails the delete, so the
 * statements after it do not run. */
static void delete_compaction_refused_fails_the_delete(void)
{
    int refusing;
    int ran_on = refused_runs_that_ran_on(
        "var phase = 0, o = {}; for (var k = 0; k < 24; k++) o['p' + k] = k;",
        "for (var k = 0; k < 24; k++) { phase = 1; delete o['p' + k]; phase = 5; }", 400, &refusing);
    assert(refusing > 20);
    assert(ran_on == 0);
}

/* The same through a.length = 0 on an array with sparse elements, which deletes them one by one. */
static void array_truncation_compaction_refused_fails_the_store(void)
{
    int refusing;
    int ran_on = refused_runs_that_ran_on(
        "var phase = 0, a = []; for (var k = 0; k < 40; k++) a[k * 1000003] = k;",
        "phase = 1; a.length = 0; phase = 5;", 600, &refusing);
    assert(refusing > 20);
    assert(ran_on == 0);
}

/* JS_ToObject gives a string primitive a String wrapper and defines its length. With String.prototype's initial shape shared
 * (an object made from it), that define clones the shape, and a refused clone fails the wrapper, so the delete that asked
 * for it does not complete. */
static void string_wrapper_length_refused_fails_the_delete(void)
{
    int refusing;
    int ran_on = refused_runs_that_ran_on(
        "var phase = 0, keepS = Object.create(String.prototype);",
        "'use strict'; phase = 1; delete 'abc'.foo; phase = 5;", 400, &refusing);
    assert(refusing > 20);
    assert(ran_on == 0);
}

/* a global regexp recompiled from its own lastIndex (quickjs-ng 3d5cb14): the match of String.prototype.replace with a global
 * regexp must read its bytecode after lastIndex, whose valueOf may recompile the regexp and free the old bytecode */
static void cng1827_regexp_delete_recompile_in_last_index(void)
{
    static const char code[] =
        "var regexp = new RegExp('a', 'g'), unrelated;\n"
        "Object.defineProperty(regexp, 'constructor', { get() {\n"
        "  regexp.lastIndex = { valueOf() { regexp.compile('b', 'g'); unrelated = new RegExp('c', 'g'); return 0; } };\n"
        "  return RegExp;\n"
        "} });\n"
        "if ('ccc'.replace(regexp, '') !== 'ccc') throw new Error('wrong result');\n"
        "if (regexp.source !== 'b' || unrelated.source !== 'c') throw new Error('wrong regexps');\n";
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);
    JSValue ret = eval(ctx, code);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

/* the first call declines, so the one that stops the call comes at least one pass in */
static int interrupt_on_second_call(JSContext *ctx, void *opaque)
{
    return ++*(int *)opaque >= 2;
}

/* find, findIndex, findLast and findLastIndex release the element at the end of each pass; an interrupt that stops the call
 * at the next pass must not release it again (quickjs-ng e22ce4d). The array holds each object once, so a second release
 * frees an object the array still owns and the teardown touches it. The loop and each call poll once, so which of the two
 * the handler's second call lands on depends on the parity of the polls before it: the preamble polls shift it, and the
 * cell runs both parities. */
static void cng1826_array_find_interrupt_frees_the_element_once(void)
{
    static const char *const calls[] = {
        "a.find(Array.isArray)", "a.findIndex(Array.isArray)", "a.findLast(Array.isArray)", "a.findLastIndex(Array.isArray)",
    };
    size_t i, shift;
    for (i = 0; i < countof(calls); i++) {
        for (shift = 0; shift < 2; shift++) {
            char code[256];
            int polls = 0;
            JSRuntime *rt = new_runtime();
            JSContext *ctx = JS_NewContext(rt);
            JSValue ret = eval(ctx, "var a = Array.from({ length: 60000 }, () => ({}));");
            assert(!JS_IsException(ret));
            JS_FreeValue(ctx, ret);
            JS_SetInterruptHandler(rt, interrupt_on_second_call, &polls);
            snprintf(code, sizeof(code), "%s%s;", shift ? "Array.isArray(1); " : "", calls[i]);
            ret = eval(ctx, code);
            /* the interrupt did stop the call, past its first pass */
            assert(JS_IsException(ret) && polls >= 2);
            JS_FreeValue(ctx, ret);
            JS_FreeValue(ctx, JS_GetException(ctx));
            JS_SetInterruptHandler(rt, NULL, NULL);
            JS_FreeContext(ctx);
            JS_FreeRuntime(rt);
        }
    }
}

static void spin_watchdog(int sig)
{
    static const char msg[] = "Assertion failed: compiling a \\p{Script=...} class never returned after a failed allocation\n";
    (void)sig;
    if (write(2, msg, sizeof(msg) - 1) < 0) {}
    _exit(1);
}

/* unicode_script() ended its failure path with a jump to itself, so a refused allocation while a script class compiled spun
 * (Script=) or freed the same buffers again (Script_Extensions=); the watchdog turns the spin into a failing cell
 * (quickjs-ng 081d50c). */
static void cng081d50c_unicode_script_allocation_failure(void)
{
    signal(SIGALRM, spin_watchdog);
    alarm(60);
    sweep_compile("[/\\p{sc=Latin}/u, /\\p{scx=Latin}/u, /[\\p{Script=Greek}x]/v, /\\p{scx=Common}/u, /\\p{sc=Unknown}/u].length;",
                  JS_EVAL_TYPE_GLOBAL);
    alarm(0);
}

/* the same failure with only Script_Extensions classes, refused from the last allocation down: an unfixed engine spins
 * at the first refusal that leaves no buffer to free (the sweep above hits that one first and never gets further), and
 * a later refusal frees the two buffers again, which ASan reports as a use after free instead of waiting out the
 * watchdog */
static void cng081d50c_unicode_script_extensions_allocation_failure(void)
{
    static const char src[] = "[/\\p{scx=Latin}/u, /\\p{scx=Common}/u, /[\\p{scx=Greek}x]/v].length;";
    long n, requests = compile_with_alloc_failure(src, JS_EVAL_TYPE_GLOBAL, 0);
    assert(requests > 0);
    signal(SIGALRM, spin_watchdog);
    alarm(60);
    for (n = requests; n >= 1; n--)
        compile_with_alloc_failure(src, JS_EVAL_TYPE_GLOBAL, n);
    alarm(0);
}

/* The three exports of the embedder patch, defined by the engine and declared in no header. */
int JS_DefineLazyGlobal(JSContext *ctx, const char *name, JSValue (*init)(JSContext *, void *), void *opaque, int flags);
int JS_ChargeInterrupt(JSContext *ctx, int64_t units);
JSValue JS_ConcatStringsOwned(JSContext *ctx, JSValue a, JSValue b);

static int lazy_inits;

static JSValue lazy_init_object(JSContext *ctx, void *opaque)
{
    lazy_inits++;
    return JS_NewObject(ctx);
}

static JSValue lazy_init_throw(JSContext *ctx, void *opaque)
{
    lazy_inits++;
    return JS_ThrowTypeError(ctx, "lazy init failed");
}

/* Adds 300 properties to the global object, which moves its property table while the engine is initialising a
 * property of it: a pointer into the old table that the engine kept would be a use after free. */
static JSValue lazy_init_grow(JSContext *ctx, void *opaque)
{
    JSValue g = JS_GetGlobalObject(ctx);
    char name[32];
    int i;

    lazy_inits++;
    for (i = 0; i < 300; i++) {
        snprintf(name, sizeof(name), "lazyGrow%d", i);
        if (JS_SetPropertyStr(ctx, g, name, JS_NewInt32(ctx, i)) < 0) {
            JS_FreeValue(ctx, g);
            return JS_EXCEPTION;
        }
    }
    JS_FreeValue(ctx, g);
    return JS_NewObject(ctx);
}

/* Defines a lazy global and reads it with the allocator refusing the n-th request of the two calls, for every n. Every
 * refusal is the recorded memory limit and ends in an exception, a refused define leaves no property, init runs at most
 * once, and nothing leaks (LeakSanitizer): the record the define allocates is freed on every path. */
static void lazy_global_sweep(JSValue (*init)(JSContext *, void *), bool init_throws)
{
    long n, requests = 0;

    for (n = 0; n <= requests; n++) {
        JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
        JSContext *ctx = JS_NewContext(rt);
        JSValue g = JS_GetGlobalObject(ctx), v = JS_UNDEFINED, t;
        bool read_failed = false;
        int rc;

        lazy_inits = 0;
        alloc_failure.requests = 0;
        alloc_failure.fail_at = n;
        alloc_failure.span = 0;
        alloc_failure.armed = true;
        rc = JS_DefineLazyGlobal(ctx, "lazyCell", init, NULL, JS_PROP_C_W_E);
        if (rc == 0) {
            v = JS_GetPropertyStr(ctx, g, "lazyCell");
            read_failed = JS_IsException(v);
        }
        alloc_failure.armed = false;
        if (n == 0) {
            requests = alloc_failure.requests;
            assert(requests > 0 && rc == 0 && read_failed == init_throws && lazy_inits == 1);
        } else {
            assert(JS_HasHeapRefused(rt));
            assert(rc != 0 || read_failed);
        }
        assert(lazy_inits <= 1);
        if (rc != 0 || read_failed)
            JS_FreeValue(ctx, JS_GetException(ctx));
        JS_FreeValue(ctx, v);
        JS_ResetStopping(rt);
        t = JS_GetPropertyStr(ctx, g, "lazyCell");
        if (rc != 0)
            assert(JS_IsUndefined(t));
        if (JS_IsException(t))
            JS_FreeValue(ctx, JS_GetException(ctx));
        JS_FreeValue(ctx, t);
        assert(lazy_inits <= 1); /* a refused init is not retried by the second read */
        JS_FreeValue(ctx, g);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
}

static void lazy_global_define_and_first_read_allocation_failure(void)
{
    lazy_global_sweep(lazy_init_object, false);
}

static void lazy_global_failing_init_allocation_failure(void)
{
    lazy_global_sweep(lazy_init_throw, true);
}

static void lazy_global_init_that_grows_the_global_object(void)
{
    lazy_global_sweep(lazy_init_grow, false);
}

/* A lazy global that is never read, deleted unread, or still unread at teardown frees its record and its hold on the
 * context; the engine's own leak check (JS_ABORT_ON_LEAKS) and LeakSanitizer see anything left. */
static void lazy_global_unread_is_freed(void)
{
    JSRuntime *rt = new_runtime();
    JSContext *ctx = JS_NewContext(rt);
    JSValue ret;

    lazy_inits = 0;
    assert(JS_DefineLazyGlobal(ctx, "lazyKept", lazy_init_object, NULL, JS_PROP_C_W_E) == 0);
    assert(JS_DefineLazyGlobal(ctx, "lazyGone", lazy_init_object, NULL, JS_PROP_C_W_E) == 0);
    assert(JS_DefineLazyGlobal(ctx, "lazyKept", lazy_init_object, NULL, JS_PROP_C_W_E) == -1);
    JS_FreeValue(ctx, JS_GetException(ctx));
    ret = eval(ctx, "delete globalThis.lazyGone");
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    assert(lazy_inits == 0);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static int stop_on_charge(JSContext *ctx, void *opaque)
{
    return 1;
}

/* The stop of a charge is the uncatchable interrupt error and the return is -1 whichever allocation is refused while the
 * error is built. */
static void charge_interrupt_stops_the_call_under_any_refusal(void)
{
    long n, requests = 0;

    for (n = 0; n <= requests; n++) {
        JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
        JSContext *ctx = JS_NewContext(rt);
        JSValue exc;
        int rc;

        JS_SetInterruptHandler(rt, stop_on_charge, NULL);
        alloc_failure.requests = 0;
        alloc_failure.fail_at = n;
        alloc_failure.span = 0;
        alloc_failure.armed = true;
        rc = JS_ChargeInterrupt(ctx, (int64_t)1 << 40);
        alloc_failure.armed = false;
        if (n == 0)
            requests = alloc_failure.requests;
        assert(rc == -1);
        exc = JS_GetException(ctx);
        assert(JS_IsUncatchableError(exc));
        JS_FreeValue(ctx, exc);
        JS_SetInterruptHandler(rt, NULL, NULL);
        JS_ResetStopping(rt);
        assert(JS_ChargeInterrupt(ctx, 1) == 0);
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
    }
}

/* With no handler at all, a charge after a refused allocation still ends the call: the engine's stop does not depend on
 * the embedder installing one. */
static void charge_interrupt_after_a_refused_allocation_ends_the_call(void)
{
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    size_t len = 200000;
    char *buf = malloc(len);
    JSValue s, exc;

    assert(buf);
    memset(buf, 'a', len);
    assert(JS_ChargeInterrupt(ctx, 1) == 0);
    alloc_failure.min_size = 100000;
    alloc_failure.armed = true;
    s = JS_NewStringLen(ctx, buf, len);
    alloc_failure.armed = false;
    alloc_failure.min_size = 0;
    free(buf);
    assert(JS_IsException(s) && JS_HasHeapRefused(rt));
    JS_FreeValue(ctx, JS_GetException(ctx));
    assert(JS_ChargeInterrupt(ctx, 1) == -1);
    exc = JS_GetException(ctx);
    assert(JS_IsUncatchableError(exc));
    JS_FreeValue(ctx, exc);
    JS_ResetStopping(rt);
    assert(JS_ChargeInterrupt(ctx, 1) == 0);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
}

static JSValue concat_operand(JSContext *ctx, int kind)
{
    static const char euro[] = "\xE2\x82\xAC";
    size_t i, n = kind == 1 || kind == 3 ? 600 : 3, w = kind == 2 || kind == 3 ? 3 : 1;
    char *buf;
    JSValue v;

    switch (kind) {
    case 4: /* a rope */
        return JS_ConcatStringsOwned(ctx, concat_operand(ctx, 1), concat_operand(ctx, 3));
    case 5: /* not a string: converted with ToString, as JS_ConcatString does */
        return JS_NewInt32(ctx, 7);
    case 6:
        return JS_NewStringLen(ctx, "", 0);
    }
    buf = malloc(n * w + 1);
    assert(buf);
    for (i = 0; i < n; i++) {
        if (w == 3)
            memcpy(buf + i * 3, euro, 3);
        else
            buf[i] = 'a';
    }
    v = JS_NewStringLen(ctx, buf, n * w);
    free(buf);
    return v;
}

/* Both references go to the call, on success and on every refusal: LeakSanitizer sees a reference the export kept, and
 * ASan one it released twice. The operands cover narrow, wide, long, rope, empty and non-string pairs. */
static void concat_strings_owned_allocation_failure(void)
{
    int ka, kb;

    for (ka = 0; ka < 7; ka++) {
        for (kb = 0; kb < 7; kb++) {
            long n, requests = 0;
            for (n = 0; n <= requests; n++) {
                JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
                JSContext *ctx = JS_NewContext(rt);
                JSValue a = concat_operand(ctx, ka), b = concat_operand(ctx, kb), r;

                assert(!JS_IsException(a) && !JS_IsException(b));
                alloc_failure.requests = 0;
                alloc_failure.fail_at = n;
                alloc_failure.span = 0;
                alloc_failure.armed = true;
                r = JS_ConcatStringsOwned(ctx, a, b);
                alloc_failure.armed = false;
                if (n == 0) {
                    requests = alloc_failure.requests;
                    assert(!JS_IsException(r));
                } else if (JS_HasHeapRefused(rt)) {
                    assert(JS_IsException(r));
                }
                if (JS_IsException(r))
                    JS_FreeValue(ctx, JS_GetException(ctx));
                JS_FreeValue(ctx, r);
                JS_ResetStopping(rt);
                JS_FreeContext(ctx);
                JS_FreeRuntime(rt);
            }
        }
    }
}

/* A marker a site stored would be a wrong value for script (typeof "unknown"). An unchecked site ignores the refusal, so script
 * holds the marker until the next call, loop or handler ends the run (ADR-0179 D9). */
typedef struct { const char *name, *setup, *site; bool unchecked; } StoreSite;

static const StoreSite store_sites[] = {
    { "fill", "var O = { length: 40 }, V = 2n ** 80n;", "Array.prototype.fill.call(O, V)" },
    { "fill, sparse array", "var O = []; O[1000003] = 1; O.length = 40;", "O.fill('v')" },
    { "typed-array set, strings", "var A = new BigInt64Array(4), S = ['0x1ffffffffffffffff', '-98765432109876543210', '3', '4'];", "A.set(S)" },
    { "typed-array set, BigInt elements", "var A = new BigInt64Array(4), S = new BigUint64Array([B, B, B]);", "A.set(S)" },
    { "typed-array set, String object", "var A = new Float64Array(4), S = new String('123');", "A.set(S)" },
    { "concat, BigInt elements", "var S = new BigUint64Array([B, B, B]); S[Symbol.isConcatSpreadable] = true;", "[1].concat(S, S)" },
    { "concat into an array script holds", "var S = new BigUint64Array([B, B, B]), A = [1]; S[Symbol.isConcatSpreadable] = true;"
      " A.constructor = { [Symbol.species]: function () { return T; } };", "A.concat(S, S)" },
    { "concat, String object", "var S = new String('\u0661\u0662\u0663'); S[Symbol.isConcatSpreadable] = true;", "[1].concat(S, S)" },
    { "splice, array-like", "var O = { length: 6, 0: 'a', 1: 'b', 2: 'c', 3: 'd', 4: 'e', 5: 'f' };", "Array.prototype.splice.call(O, 1, 2, B, B, B, B)" },
    { "splice, array", "var O = [1, 2, 3, 4, 5, 6];", "O.splice(1, 2, B, B, B, B, B, B, B, B, B, B)" },
    { "slice, BigInt elements", "var O = new BigUint64Array([B, B, B]);", "Array.prototype.slice.call(O, 0, 3)" },
    { "toSpliced, BigInt elements", "var O = new BigUint64Array([B, B, B]);", "Array.prototype.toSpliced.call(O, 0, 1)" },
    { "JSON.parse, object", "var J = '{\"a\":\"\u0661\u0662\",\"b\":{\"c\":[1.5,\"x\\\\ny\",null]},\"12\":true}';", "JSON.parse(J)" },
    { "JSON.parse, reviver", "var J = '{\"a\":\"\u0661\u0662\",\"b\":{\"c\":[1.5,\"x\\\\ny\"]}}';",
      "JSON.parse(J, function (k, v) { kind = typeof v; return v; })" },
    { "define, object literal", "var S = [1, 2, 3];", "({ a: 1, ['b' + S]: B + B, 14: S })" },
    { "define, spread", "var S = new String('\u0661\u0662\u0663');", "({ ...S })" },
    { "define, fromEntries", "var S = [['a', B], ['b', B]];", "Object.fromEntries(S)" },
    { "set, assign", "var S = new String('\u0661\u0662\u0663');", "Object.assign(T, S)" },
    { "set, Reflect.set", "var K = ['k'];", "Reflect.set(T, K, B)" },
    { "set, computed key", "var K = ['k'];", "T[K] = B + B" },
    { "element read", "var S = new BigUint64Array([B]);", "S[0]", true },
};

/* ran_on: a statement after the site ran. escaped: the embedder's function or a handler ran. seen: script held a marker while it ran.
 * held: one lies in what the site built, for a call the embedder starts anew. */
typedef struct { bool refused, in_site, ran_on, escaped, seen, held, uncatchable, unread; long requests; } StoreRun;

static int global_int(JSContext *ctx, const char *name)
{
    JSValue global = JS_GetGlobalObject(ctx), v = JS_GetPropertyStr(ctx, global, name);
    int32_t n = 0;

    assert(JS_VALUE_GET_TAG(v) == JS_TAG_INT);
    JS_ToInt32(ctx, &n, v);
    JS_FreeValue(ctx, global);
    return n;
}

static int embedder_calls;

static JSValue count_call(JSContext *ctx, JSValueConst this_val, int argc, JSValueConst *argv)
{
    embedder_calls++;
    return JS_UNDEFINED;
}

static StoreRun run_store_site(const StoreSite *s, long fail_at)
{
    static const char go[] =
        "function go() { try { phase = 1; let v = %s; phase = 2; kind = typeof v; R = v; embedder(v); }"
        " catch (e) { handled = 1; } finally { closed = 1; } }"
        "function holds(v, d) { if (typeof v == 'unknown') return true; if (d > 4 || v === null || typeof v != 'object') return false;"
        " return keys(v).some(function (k) { return holds(v[k], d + 1); }); }"
        "function check() { return holds(R, 0) || holds(T, 0); }";
    char code[2048];
    JSRuntime *rt = JS_NewRuntime2(&failing_mf, NULL);
    JSContext *ctx = JS_NewContext(rt);
    JSValue global, f, ret, exc;
    StoreRun r = { 0 };
    const char *kind;
    int phase;

    /* The engine builds Reflect at its first use: check() needs it whatever the site was refused. */
    ret = eval(ctx, "var phase = 0, kind = '', handled = 0, closed = 0, R = 0, T = [], B = 2n ** 63n, keys = Reflect.ownKeys;");
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    ret = eval(ctx, s->setup);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    assert(snprintf(code, sizeof(code), go, s->site) < (int)sizeof(code));
    ret = eval(ctx, code);
    assert(!JS_IsException(ret));
    JS_FreeValue(ctx, ret);
    global = JS_GetGlobalObject(ctx);
    JS_SetPropertyStr(ctx, global, "embedder", JS_NewCFunction(ctx, count_call, "embedder", 1));
    embedder_calls = 0;
    f = JS_GetPropertyStr(ctx, global, "go");
    alloc_failure.requests = 0;
    alloc_failure.fail_at = fail_at;
    alloc_failure.span = 0;
    alloc_failure.armed = true;
    ret = JS_Call(ctx, f, JS_UNDEFINED, 0, NULL);
    alloc_failure.armed = false;
    r.requests = alloc_failure.requests;
    r.refused = JS_HasHeapRefused(rt);
    exc = JS_GetException(ctx);
    r.uncatchable = JS_IsException(ret) && JS_IsUncatchableError(exc);
    JS_FreeValue(ctx, exc);
    JS_FreeValue(ctx, ret);
    phase = global_int(ctx, "phase");
    r.in_site = phase == 1;
    r.escaped = embedder_calls || global_int(ctx, "handled") || global_int(ctx, "closed");
    r.ran_on = phase == 2 || r.escaped;
    if (r.refused && r.ran_on)
        printf("  %s, request %ld refused: phase %d, catch %d, finally %d, calls %d\n", s->name, fail_at, phase,
               global_int(ctx, "handled"), global_int(ctx, "closed"), embedder_calls);
    JS_ResetStopping(rt);
    JS_FreeValue(ctx, f);
    ret = JS_GetPropertyStr(ctx, global, "kind");
    kind = JS_ToCString(ctx, ret);
    r.seen = kind && !strcmp(kind, "unknown");
    JS_FreeCString(ctx, kind);
    JS_FreeValue(ctx, ret);
    f = JS_GetPropertyStr(ctx, global, "check");
    ret = JS_Call(ctx, f, JS_UNDEFINED, 0, NULL);
    if (JS_IsException(ret)) {
        /* Reading a marker out of a property throws this, so the site left one behind. */
        JSValue e = JS_GetException(ctx);
        const char *m = JS_ToCString(ctx, e);
        if (!m || !strstr(m, "exception without a value")) {
            printf("  %s, request %ld: reading the result back threw: %s\n", s->name, fail_at, m ? m : "nothing readable");
            r.unread = true;
        }
        JS_FreeCString(ctx, m);
        JS_FreeValue(ctx, e);
        r.held = true;
    } else {
        r.held = JS_VALUE_GET_BOOL(ret);
    }
    JS_FreeValue(ctx, f);
    JS_FreeValue(ctx, global);
    JS_FreeContext(ctx);
    JS_FreeRuntime(rt);
    return r;
}

/* A refusal at any allocation of a site ends the call before any later call or handler, and before any later statement unless
 * the site is unchecked. The run with no refusal is the control. */
static void store_site_refusal_ends_the_call(void)
{
    size_t i;
    int bad = 0;

    setvbuf(stdout, NULL, _IOLBF, 0);
    for (i = 0; i < countof(store_sites); i++) {
        const StoreSite *s = &store_sites[i];
        StoreRun r = run_store_site(s, 0);
        long n, requests = r.requests, in_site = 0, held = 0, ran_on = 0, escaped = 0, seen = 0, caught = 0, unread = 0;
        bool wrong;

        if (r.refused || !r.escaped || embedder_calls != 1 || r.in_site || r.held) {
            printf("case %s: the control run did not complete\n", s->name);
            bad++;
        }
        for (n = 1; n <= requests; n++) {
            r = run_store_site(s, n);
            assert(r.refused);
            in_site += r.in_site;
            held += r.held;
            ran_on += r.ran_on;
            escaped += r.escaped;
            seen += r.seen;
            caught += !r.uncatchable;
            unread += r.unread;
        }
        printf("site %-36s requests %3ld, refused in the site %3ld, ran on %ld, escaped %ld, saw the marker %ld, not uncatchable %ld, marker left behind %ld\n",
               s->name, requests, in_site, ran_on, escaped, seen, caught, held);
        wrong = (s->unchecked ? !seen || !held : !in_site || ran_on || seen) || escaped || caught || unread;
        if (wrong)
            printf("case %s: see its site line\n", s->name);
        bad += wrong;
    }
    assert(!bad);
}

#define CELL(n) { #n, n }
static const struct { const char *name; void (*fn)(void); } cells[] = {
    CELL(c4322ed3_out_of_memory_exception_runs_no_gc),
    CELL(c05fb7b4_finalization_registry_job_oom),
    CELL(cc8af6d2_regexp_last_index_out_of_memory),
    CELL(c4d92d1a_parser_allocation_failure),
    CELL(c9184c72_parser_scope_allocation_failure),
    CELL(cb02310a_parser_label_out_of_memory),
    CELL(ce03318f_regexp_allocation_failure),
    CELL(ced94da4_array_length_oom),
    CELL(cec27050_for_in_out_of_memory),
    CELL(c90aae9a_bind_out_of_memory),
    CELL(cfe59eed_own_property_value_allocation_failure),
    CELL(c1da9ee2_function_name_allocation_failure),
    CELL(cd4a9d4c_exception_value_not_stored),
    CELL(cc416edd_for_in_key_allocation_failure),
    CELL(cecf8a87_normalize_out_of_memory),
    CELL(cae8e980_atom_allocation_failure),
    CELL(lazy_builtin_load_allocation_failure),
    CELL(cfad2647_exception_without_value),
    CELL(cfad2647_marker_never_reaches_a_handler),
    CELL(cfad2647_uncatchable_error_runs_no_handler),
    CELL(c4d92d1a_eval_failure_is_out_of_memory),
    CELL(cfad2647_building_an_error_leaves_nothing_pending),
    CELL(cfad2647_script_runs_after_an_error_is_built),
    CELL(c81226e0_finalizer_allocation_runs_no_gc),
    CELL(cd128cac_weak_map_symbol_key_teardown),
    CELL(cc35fdd9_set_prototype_out_of_memory),
    CELL(c397b59c_promise_combinator_out_of_memory),
    CELL(c397dc5f_set_property_lazy_prototype_out_of_memory),
    CELL(cng1844_weak_map_symbol_values_finalizer),
    CELL(closure_variable_limit_in_a_function_inside_eval),
    CELL(closure_table_growth_refused_in_a_function_inside_eval),
    CELL(variable_table_growth_refused_then_more_declarations),
    CELL(destructured_parameter_without_a_slot),
    CELL(suspending_opcode_in_a_normal_function),
    CELL(async_generator_return_state),
    CELL(atom_string_is_not_appended_in_place),
    CELL(hashed_key_appended_in_place_answers_for_old_and_new_contents),
    CELL(compile_that_lost_allocations_returns_no_function),
    CELL(atom_hash_growth_refused_fails_the_atom),
    CELL(shape_hash_growth_refused_fails_the_object),
    CELL(delete_compaction_refused_fails_the_delete),
    CELL(array_truncation_compaction_refused_fails_the_store),
    CELL(string_wrapper_length_refused_fails_the_delete),
    CELL(cng1827_regexp_delete_recompile_in_last_index),
    CELL(cng1826_array_find_interrupt_frees_the_element_once),
    CELL(cng081d50c_unicode_script_allocation_failure),
    CELL(cng081d50c_unicode_script_extensions_allocation_failure),
    CELL(lazy_global_define_and_first_read_allocation_failure),
    CELL(lazy_global_failing_init_allocation_failure),
    CELL(lazy_global_init_that_grows_the_global_object),
    CELL(lazy_global_unread_is_freed),
    CELL(charge_interrupt_stops_the_call_under_any_refusal),
    CELL(charge_interrupt_after_a_refused_allocation_ends_the_call),
    CELL(concat_strings_owned_allocation_failure),
    CELL(store_site_refusal_ends_the_call),
};

int main(int argc, char **argv)
{
    size_t i;
    if (argc == 2 && !strcmp(argv[1], "--list")) {
        for (i = 0; i < countof(cells); i++) puts(cells[i].name);
        return 0;
    }
    if (argc != 2) { fprintf(stderr, "usage: %s <cell>|--list\n", argv[0]); return 2; }
    for (i = 0; i < countof(cells); i++) {
        if (!strcmp(argv[1], cells[i].name)) { cells[i].fn(); puts("ok"); return 0; }
    }
    fprintf(stderr, "no such cell: %s\n", argv[1]);
    return 2;
}
