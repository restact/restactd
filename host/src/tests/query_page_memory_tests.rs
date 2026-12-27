//! A verb's one `object.query` page fits the memory of the verb that asked for it: a script or compiled verb
//! never ends `memory-limit` on a page the host chose, and the cursor walk still returns every row.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use serde_json::{json, Value};

use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{Attrs, FsStore, Store};
use crate::tests::require_artifact::{missing, Artifact};
use crate::tests::wall_rig::{alice, js_runner, read_artifact};
use crate::tests::wasi_wall_tests::wait_opts;
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const PROBE_REL: &str = "../examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm";
const ROWS: usize = 40;

/// Input `prefix|orderBy|token`, one page at the largest limit asked; answers `token|path,path`.
const JS: &str = r#"function invoke(i) {
  var a = i.split("|");
  var q = { prefix: a[0], limit: 100 };
  if (a[1]) q.orderBy = a[1];
  if (a[2]) q.cursor = { orderValue: a[2], path: "" };
  var p = obj.query(q);
  return (p.cursor ? p.cursor.orderValue : "") + "|" + p.objects.map(function (o) { return o.path; }).join(",");
}"#;

const PY: &str = r#"def invoke(i):
    prefix, order, token = i.split('|')
    cursor = {'order_value': token, 'path': ''} if token else None
    p = obj.query(prefix=prefix, order_by=order or None, limit=100, cursor=cursor)
    after = '' if p.cursor is None else p.cursor.order_value
    return after + '|' + ','.join([r.path for r in p.objects])
"#;

/// About 900 KB of text a row.
fn big_text() -> (&'static str, Value) {
    ("body", Value::String("x".repeat(900 * 1024)))
}

/// The most guest objects per estimated byte: empty arrays and objects side by side, a power of two of them so
/// the host's estimate has no slack, and one chain nested near the parser's depth limit.
fn nested() -> (&'static str, Value) {
    let mut items: Vec<Value> = (0..32_767).map(|i| if i % 2 == 0 { json!([]) } else { json!({}) }).collect();
    items.push((0..100).fold(json!([]), |inner, _| Value::Array(vec![inner])));
    ("flat", Value::Array(items))
}

/// Many small values that take little room in the estimate and the most in the Python runner.
fn booleans() -> (&'static str, Value) {
    ("flags", Value::Array((0..4096).map(|i| json!(i % 2 == 0)).collect()))
}

#[derive(Clone, Copy)]
enum Tier {
    Js,
    Py,
    Compiled,
}

/// A host over a file store holding `ROWS` rows of `member` under `q/`, with `q:run` deployed. `None` when
/// an artifact is missing and not required.
fn host(
    tier: Tier,
    process: bool,
    member: (&str, Value),
    memory: usize,
) -> Option<(Arc<dyn Executor>, tempfile::TempDir)> {
    let (code, media) = match tier {
        Tier::Js => (js_runner()?, "text/javascript"),
        Tier::Py => {
            let path = crate::tests::http_verb_py_tests::py_runner()?;
            (std::fs::read(path).expect("read py-runner"), "text/x-python")
        }
        Tier::Compiled => (read_artifact(PROBE_REL, "obj_probe_sdk.wasm", Artifact::Demo)?, "application/wasm"),
    };
    let dir = tempfile::tempdir().unwrap();
    let open = || Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("open FsStore"));
    let store = open();
    for i in 0..ROWS {
        let mut a = Attrs::new();
        a.insert("$owner".into(), json!("alice"));
        a.insert(member.0.into(), member.1.clone());
        store.put_attrs(&format!("q/r{i:02}"), &a).expect("seed");
    }
    let runner = (!matches!(tier, Tier::Compiled)).then_some((media, code.as_slice()));
    let exec: Arc<dyn Executor> = if process {
        let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
            missing(Artifact::Demo, "restactd binary");
            return None;
        };
        let inner = WasmtimeExecutor::new(open()).expect("executor");
        let data = dir.path().to_str().unwrap().to_string();
        let mut pe = ProcessExecutor::new(inner, Some(data)).expect("process executor");
        pe.set_confinement(None);
        open().page_token_key(&[7u8; 32]).expect("page token key");
        pe.with_test_compile_child();
        pe.set_exe(bin);
        pe.set_worker_timeout_ms(120_000);
        if let Some((media, code)) = runner {
            pe.register_script_runtime(media, code).expect("register runner");
        }
        Arc::new(pe)
    } else {
        let exec = WasmtimeExecutor::new(open()).expect("executor");
        if let Some((media, code)) = runner {
            exec.register_script_runtime(media, code).expect("register runner");
        }
        Arc::new(exec)
    };
    let mut opts: DeployOptions = wait_opts();
    opts.grant_data = true;
    opts.policy = crate::policy::Policy::default_for("alice");
    opts.limits = Limits { fuel: 50_000_000_000, wall_clock_ms: 30_000, memory_bytes: memory };
    match tier {
        Tier::Compiled => {
            exec.deploy("q:run", &code, opts).expect("deploy obj-probe-sdk");
        }
        Tier::Js | Tier::Py => {
            opts.source_media_type = media.to_string();
            let source = if matches!(tier, Tier::Js) { JS } else { PY };
            exec.deploy_source("q:run", source.as_bytes(), opts).expect("deploy script");
        }
    }
    Some((exec, dir))
}

fn invoke(exec: &Arc<dyn Executor>, input: String, what: &str) -> String {
    let out = exec.invoke("q:run", Some(VerbKind::Action), &alice(), input.into_bytes());
    let out = out.unwrap_or_else(|e| panic!("{what}: {e:?}"));
    String::from_utf8(out).expect("text")
}

fn every_row() -> Vec<String> {
    (0..ROWS).map(|i| format!("q/r{i:02}")).collect()
}

/// The whole cursor walk of a script verb, one invocation a page.
fn script_walk(tier: Tier, process: bool, member: (&str, Value), order: &str) {
    script_walk_in(tier, process, member, order, Limits::default().memory_bytes);
}

fn script_walk_in(tier: Tier, process: bool, member: (&str, Value), order: &str, memory: usize) {
    let row_bytes = crate::strict_json::parsed_size(&member.1);
    let Some((exec, _dir)) = host(tier, process, member, memory) else { return };
    let (mut token, mut seen, mut pages) = (String::new(), Vec::new(), Vec::new());
    loop {
        let at = format!("page {} (rows so far a page: {pages:?}, about {row_bytes} parsed bytes a row)", pages.len());
        let out = invoke(&exec, format!("q/|{order}|{token}"), &at);
        let (next, paths) = out.split_once('|').unwrap_or_else(|| panic!("{at}: {out}"));
        let rows: Vec<String> = paths.split(',').filter(|p| !p.is_empty()).map(str::to_string).collect();
        assert!(!rows.is_empty(), "{at}: an empty page");
        assert!(pages.len() < ROWS, "{at}: the walk did not end");
        if pages.is_empty() {
            assert!(!next.is_empty(), "{at}: {ROWS} rows came as one page of {}", rows.len());
        }
        pages.push(rows.len());
        seen.extend(rows);
        token = next.to_string();
        if token.is_empty() {
            break;
        }
    }
    let share = if matches!(tier, Tier::Py) { 12 } else { 4 };
    let limit = memory.min(crate::wasm_exec::frame::SCRIPT_HEAP_BYTES) / share;
    let most = limit / row_bytes + 1;
    assert!(pages.iter().all(|&rows| rows <= most), "at most {most} rows fit a page of {limit} bytes: {pages:?}");
    seen.sort();
    assert_eq!(seen, every_row(), "every row once over pages {pages:?}");
}

/// The compiled probe answers one page's paths and no cursor, so the page is shown short of the data.
fn compiled_page(process: bool, member: (&str, Value)) {
    let row_bytes = crate::strict_json::parsed_size(&member.1);
    let Some((exec, _dir)) = host(Tier::Compiled, process, member, Limits::default().memory_bytes) else { return };
    let out = invoke(&exec, "query q/".to_string(), &format!("about {row_bytes} parsed bytes a row"));
    let rows = out.split(',').filter(|p| !p.is_empty()).count();
    assert!((1..ROWS).contains(&rows), "one page of {rows} rows, about {row_bytes} parsed bytes each");
}

macro_rules! cells {
    ($($name:ident: $body:expr;)*) => {$(
        #[test]
        fn $name() {
            $body;
        }
    )*};
}

cells! {
    a_js_verbs_page_of_large_text_fits_its_heap: script_walk(Tier::Js, false, big_text(), "");
    a_js_verbs_page_of_nested_empties_fits_its_heap: script_walk(Tier::Js, false, nested(), "");
    a_js_verbs_page_ordered_by_nested_empties_fits_its_heap: script_walk(Tier::Js, false, nested(), "flat");
    a_python_verbs_page_of_large_text_fits_its_heap: script_walk(Tier::Py, false, big_text(), "");
    a_python_verbs_page_of_nested_empties_fits_its_heap: script_walk(Tier::Py, false, nested(), "");
    a_python_verbs_page_ordered_by_nested_empties_fits_its_heap: script_walk(Tier::Py, false, nested(), "flat");
    a_python_verbs_page_of_booleans_fits_its_heap: script_walk(Tier::Py, false, booleans(), "");
    a_python_verbs_page_ordered_by_booleans_fits_its_heap: script_walk(Tier::Py, false, booleans(), "flags");
    a_python_verbs_page_fits_a_memory_limit_under_the_heap: script_walk_in(Tier::Py, false, booleans(), "", 16 << 20);
    a_js_verbs_page_fits_a_memory_limit_under_the_heap: script_walk_in(Tier::Js, false, booleans(), "", 16 << 20);
    a_compiled_verbs_page_of_large_text_fits_its_memory: compiled_page(false, big_text());
    a_compiled_verbs_page_of_nested_empties_fits_its_memory: compiled_page(false, nested());
    an_isolated_js_verbs_page_of_large_text_fits_its_heap: script_walk(Tier::Js, true, big_text(), "");
    an_isolated_js_verbs_page_of_nested_empties_fits_its_heap: script_walk(Tier::Js, true, nested(), "");
    an_isolated_python_verbs_page_of_large_text_fits_its_heap: script_walk(Tier::Py, true, big_text(), "");
    an_isolated_python_verbs_page_of_nested_empties_fits_its_heap: script_walk(Tier::Py, true, nested(), "");
    an_isolated_compiled_verbs_page_of_large_text_fits_its_memory: compiled_page(true, big_text());
    an_isolated_compiled_verbs_page_of_nested_empties_fits_its_memory: compiled_page(true, nested());
}
