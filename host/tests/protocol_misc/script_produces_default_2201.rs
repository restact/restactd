//! A script deploy that sends no `produces` answers JSON (restactd#2201).
//!
//! A deploy whose source language is `text/javascript` or `text/x-python` and that names no
//! `produces` answers `application/json`; a wasm deploy keeps the octet-stream fallback; an explicit
//! `produces` always wins, and a default follows the current code (restactd#2409). Black-box: every case
//! boots the real binary, in-process and under `RESTACT_ISOLATION=process`, and reads the type
//! through discovery, `/openapi.json`, the `/mcp` facet and the invoke response itself.
//!
//! The runner cases need the built runners (`scripts/build-js-runner.sh`, `scripts/build-py-runner.sh`) and
//! the wasm case the example verbs (`scripts/build-examples.sh`); without one they skip, and
//! `RESTACT_REQUIRE_JS`/`_PY`/`_DEMO=1` turn the skip into a failure.

use crate::c7a_host::{self, http, status_of, HostProc};
use crate::require_artifact::{self, Artifact};
use serde_json::{json, Value};
use std::path::PathBuf;

const JSON: &str = "application/json";
const OCTET: &str = "application/octet-stream";
const JS_LANG: &str = "text/javascript";
const PY_LANG: &str = "text/x-python";
const WASM: &str = "application/wasm";
const JS_OBJ: &str = r#"function invoke(i){ return {"a": 1}; }"#;
const PY_OBJ: &str = "def invoke(i):\n    return {'a': 1}\n";
const BACKENDS: [Option<&str>; 2] = [None, Some("process")];

fn py_runner() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_PY_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    default.exists().then_some(default)
}

/// A host with both runners wired, or `None` after the skip note (a failure when required).
fn start(iso: Option<&str>, extra: &[(&str, &str)]) -> Option<HostProc> {
    let js = c7a_host::require_js_runner()?;
    let Some(py) = py_runner() else {
        require_artifact::missing(Artifact::Py, "py_runner.wasm");
        return None;
    };
    let (js, py) = (js.to_string_lossy().into_owned(), py.to_string_lossy().into_owned());
    let mut env = vec![("RESTACT_JS_RUNNER_WASM", js.as_str()), ("RESTACT_PY_RUNNER_WASM", py.as_str())];
    if let Some(i) = iso {
        env.push(("RESTACT_ISOLATION", i));
    }
    env.extend_from_slice(extra);
    Some(HostProc::start(&env))
}

fn enc(s: &str) -> String {
    s.replace('{', "%7B").replace('}', "%7D").replace('+', "%2B")
}

/// `POST /act/modules` of a script; `produces` is sent only when given.
fn deploy(h: &HostProc, route: &str, kind: &str, lang: &str, produces: Option<&str>, src: &str) -> u16 {
    let mut url = format!("{}/act/modules?verb={}&kind={kind}&lang={lang}&wall_ms=30000", h.base, enc(route));
    if let Some(p) = produces {
        url.push_str(&format!("&produces={}", enc(p)));
    }
    status_of(http().post(&url).header("Content-Type", lang).send(src))
}

fn descriptor(h: &HostProc, route: &str) -> Value {
    let body = http()
        .get(&format!("{}/.well-known/restact", h.base))
        .call()
        .expect("discovery")
        .into_body()
        .read_to_string()
        .expect("discovery body");
    let doc: Value = serde_json::from_str(&body).expect("discovery json");
    doc["verbs"]
        .as_array()
        .expect("discovery verbs")
        .iter()
        .find(|v| v["route"] == route)
        .unwrap_or_else(|| panic!("{route} is not in discovery: {body}"))["verb"]
        .clone()
}

fn produces_of(h: &HostProc, route: &str) -> Option<String> {
    descriptor(h, route)["produces"].as_str().map(str::to_string)
}

fn invoke(h: &HostProc, method: &str, route: &str) -> (u16, Option<String>, String) {
    let url = format!("{}/act/{}", h.base, enc(route));
    let r = if method == "GET" { http().get(&url).call() } else { http().post(&url).send("x") };
    let resp = r.expect("invoke");
    let st = resp.status().as_u16();
    let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).map(str::to_string);
    (st, ct, resp.into_body().read_to_string().unwrap_or_default())
}

// ---- the advertised type --------------------------------------------------------------

fn a_javascript_deploy_without_produces_declares_json() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        for kind in ["function", "action"] {
            let route = format!("sp/t:js{kind}");
            assert_eq!(deploy(&h, &route, kind, JS_LANG, None, JS_OBJ), 201, "[{iso:?}] deploy {kind}");
            assert_eq!(produces_of(&h, &route).as_deref(), Some(JSON), "[{iso:?}] {kind} advertises JSON");
        }
    });
}

fn a_python_deploy_without_produces_declares_json() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        for kind in ["function", "action"] {
            let route = format!("sp/t:py{kind}");
            assert_eq!(deploy(&h, &route, kind, PY_LANG, None, PY_OBJ), 201, "[{iso:?}] deploy {kind}");
            assert_eq!(produces_of(&h, &route).as_deref(), Some(JSON), "[{iso:?}] {kind} advertises JSON");
        }
    });
}

/// An explicit value wins, including the one the default replaces and a value the verb needs for another tier.
fn an_explicit_produces_wins_over_the_script_default() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        for (lang, src) in [(JS_LANG, JS_OBJ), (PY_LANG, PY_OBJ)] {
            for (i, want) in ["text/plain", "text/html", OCTET, "application/vnd.restact.ui+json"].iter().enumerate() {
                let route = format!("sp/x{}:v{i}", lang.len());
                assert_eq!(deploy(&h, &route, "function", lang, Some(want), src), 201, "[{iso:?}] {lang} {want}");
                assert_eq!(produces_of(&h, &route).as_deref(), Some(*want), "[{iso:?}] {lang}: explicit {want} wins");
            }
        }
    });
}

/// A redeploy without `produces` re-declares (an omitted value clears the old one), so the default applies again.
fn a_redeploy_without_produces_redeclares_the_default() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        let route = "sp/t:redeploy";
        assert_eq!(deploy(&h, route, "function", JS_LANG, Some("text/html"), JS_OBJ), 201);
        assert_eq!(
            produces_of(&h, route).as_deref(),
            Some("text/html"),
            "control: the first deploy declared text/html"
        );
        assert_eq!(deploy(&h, route, "function", JS_LANG, None, JS_OBJ), 201);
        assert_eq!(produces_of(&h, route).as_deref(), Some(JSON), "[{iso:?}] the redeploy re-declares the default");
    });
}

/// `PUT :verb/code` keeps what is registered, so the default never overwrites an earlier declaration.
fn put_code_preserves_a_declaration() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        let put = |route: &str, src: &str| {
            status_of(http().put(&format!("{}/act/{route}/code", h.base)).header("Content-Type", JS_LANG).send(src))
        };
        assert_eq!(deploy(&h, "sp/t:kept", "function", JS_LANG, Some("text/html"), JS_OBJ), 201);
        assert!(put("sp/t:kept", JS_OBJ) / 100 == 2, "[{iso:?}] PUT code replaces the source");
        assert_eq!(
            produces_of(&h, "sp/t:kept").as_deref(),
            Some("text/html"),
            "[{iso:?}] PUT code keeps the declaration"
        );
    });
}

/// A component, or `None` after the skip note (a failure when required).
fn word_count() -> Option<Vec<u8>> {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let rel = "examples/word-count/target/wasm32-wasip1/release/word_count.wasm";
    let found =
        [manifest.join("..").join(rel), manifest.join("../../../..").join(rel)].into_iter().find(|p| p.exists());
    if found.is_none() {
        require_artifact::missing(Artifact::Demo, "word_count.wasm");
    }
    found.map(|p| std::fs::read(p).unwrap())
}

fn put_code(h: &HostProc, route: &str, media: &str, code: &[u8]) -> u16 {
    status_of(http().put(&format!("{}/act/{route}/code", h.base)).header("Content-Type", media).send(code))
}

/// Roll `route` back to the version its history holds under `media`; a component's entry names no source media type.
fn roll_back_to(h: &HostProc, route: &str, media: &str) -> u16 {
    let url = format!("{}/act/{route}", h.base);
    let body = http().get(&format!("{url}/history")).call().expect("history").into_body().read_to_string().unwrap();
    let doc: Value = serde_json::from_str(&body).expect("history json");
    let entry = doc["history"]
        .as_array()
        .expect("history entries")
        .iter()
        .find(|e| e["sourceMediaType"].as_str().unwrap_or(WASM) == media)
        .unwrap_or_else(|| panic!("no {media} version in the history: {body}"));
    let mut target = json!({"sha256": entry["sha256"]});
    for key in ["sourceSha256", "sourceMediaType"] {
        if let Some(v) = entry.get(key) {
            target[key] = v.clone();
        }
    }
    let r = http().post(&format!("{url}/rollback")).header("Content-Type", "application/json");
    status_of(r.send(target.to_string()))
}

/// The descriptor and the response agree: `want` is the advertised type, and with none the answer is octet-stream.
fn assert_answers(h: &HostProc, route: &str, want: Option<&str>, at: &str) {
    assert_eq!(produces_of(h, route).as_deref(), want, "{at}: the descriptor");
    let (st, ct, body) = invoke(h, "GET", route);
    assert_eq!(st, 200, "{at}: {body}");
    let want = want.unwrap_or(OCTET);
    assert!(ct.as_deref().is_some_and(|c| c.starts_with(want)), "{at}: answers {want}, got {ct:?}");
}

/// Nobody declared a type, so each replacement and rollback answers as a fresh deploy of that code would.
fn an_undeclared_type_follows_the_code() {
    let Some(wasm) = word_count() else { return };
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        let route = "sp/t:follow";
        assert_eq!(deploy(&h, route, "function", JS_LANG, None, JS_OBJ), 201);
        assert_answers(&h, route, Some(JSON), &format!("[{iso:?}] control: the script"));

        assert_eq!(put_code(&h, route, WASM, &wasm) / 100, 2, "[{iso:?}] PUT a component");
        assert_answers(&h, route, None, &format!("[{iso:?}] a component over a script"));

        assert_eq!(put_code(&h, route, PY_LANG, PY_OBJ.as_bytes()) / 100, 2, "[{iso:?}] PUT a script");
        assert_answers(&h, route, Some(JSON), &format!("[{iso:?}] a script over a component"));

        assert_eq!(roll_back_to(&h, route, WASM) / 100, 2, "[{iso:?}] roll back to the component");
        assert_answers(&h, route, None, &format!("[{iso:?}] rolled back to the component"));

        assert_eq!(roll_back_to(&h, route, JS_LANG) / 100, 2, "[{iso:?}] roll back to the script");
        assert_answers(&h, route, Some(JSON), &format!("[{iso:?}] rolled back to the script"));
    });
}

/// A policy write stores the verb again, and must not turn the default into a declaration.
fn a_policy_write_does_not_declare_the_default() {
    let Some(wasm) = word_count() else { return };
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        let route = "sp/t:policy";
        assert_eq!(deploy(&h, route, "function", JS_LANG, None, JS_OBJ), 201);
        let put = http().put(&format!("{}/act/{route}/policy", h.base)).header("Content-Type", "application/json");
        assert_eq!(status_of(put.send(r#"{"execute":["public"]}"#)) / 100, 2, "[{iso:?}] PUT policy");
        assert_answers(&h, route, Some(JSON), &format!("[{iso:?}] after the policy write"));
        assert_eq!(put_code(&h, route, WASM, &wasm) / 100, 2, "[{iso:?}] PUT a component");
        assert_answers(&h, route, None, &format!("[{iso:?}] a component after the policy write"));
    });
}

/// A declared type is the author's, so it survives every change of language, `application/json` included.
fn a_declared_type_survives_a_change_of_language() {
    let Some(wasm) = word_count() else { return };
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        for (route, declared) in [("sp/t:html", "text/html"), ("sp/t:json", JSON)] {
            assert_eq!(deploy(&h, route, "function", JS_LANG, Some(declared), JS_OBJ), 201);
            assert_eq!(put_code(&h, route, WASM, &wasm) / 100, 2, "[{iso:?}] PUT a component");
            assert_answers(&h, route, Some(declared), &format!("[{iso:?}] {declared} over a component"));
            assert_eq!(roll_back_to(&h, route, JS_LANG) / 100, 2, "[{iso:?}] roll back to the script");
            assert_answers(&h, route, Some(declared), &format!("[{iso:?}] {declared} after a rollback"));
        }
    });
}

/// A compiled verb keeps the fallback: nothing is declared and the answer is octet-stream.
fn a_wasm_deploy_without_produces_keeps_the_octet_stream_fallback() {
    let Some(wasm) = word_count() else { return };
    crate::batch::each(&BACKENDS, |iso| {
        let mut env = vec![];
        if let Some(i) = iso {
            env.push(("RESTACT_ISOLATION", i));
        }
        let h = HostProc::start(&env);
        let url = format!("{}/act/modules?verb=sp/t:wc&kind=function&wall_ms=30000", h.base);
        assert_eq!(status_of(http().post(&url).header("Content-Type", "application/wasm").send(&wasm[..])), 201);
        let declared = produces_of(&h, "sp/t:wc");
        assert!(
            matches!(declared.as_deref(), None | Some(OCTET)),
            "[{iso:?}] a wasm verb is never declared JSON by default: {declared:?}"
        );
        let resp = http().get(&format!("{}/act/sp/t:wc", h.base)).call().expect("invoke wasm verb");
        let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        assert!(ct.starts_with(OCTET), "[{iso:?}] a wasm verb answers octet-stream: {ct}");
    });
}

// ---- what the caller sees -----------------------------------------------------------------

/// The response says what the descriptor says, and the output stays hardened as any verb output is.
fn a_script_verb_that_returns_an_object_answers_application_json() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        for (route, lang, src) in [("sp/t:jsobj", JS_LANG, JS_OBJ), ("sp/t:pyobj", PY_LANG, PY_OBJ)] {
            assert_eq!(deploy(&h, route, "function", lang, None, src), 201, "[{iso:?}] {lang}");
            let resp = http().get(&format!("{}/act/{route}", h.base)).call().expect("invoke");
            let ct = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            let sniff = resp.headers().get("x-content-type-options").and_then(|v| v.to_str().ok()).map(str::to_string);
            let body = resp.into_body().read_to_string().unwrap_or_default();
            assert!(ct.starts_with(JSON), "[{iso:?}] {lang} answers {JSON}, got {ct}");
            assert_eq!(serde_json::from_str::<Value>(&body).ok(), Some(json!({"a": 1})), "[{iso:?}] {lang}: {body}");
            assert_eq!(
                sniff.as_deref(),
                Some("nosniff"),
                "[{iso:?}] {lang}: the JSON label does not lift the output hardening"
            );
        }
    });
}

/// An explicit type is what the response carries, so the default cannot override a verb that sets its own.
fn an_explicit_text_type_is_what_the_response_carries() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        let route = "sp/t:text";
        assert_eq!(
            deploy(&h, route, "function", JS_LANG, Some("text/plain"), r#"function invoke(i){ return "hello"; }"#),
            201
        );
        let (st, ct, body) = invoke(&h, "GET", route);
        assert_eq!(st, 200, "[{iso:?}] {body}");
        assert!(ct.as_deref().is_some_and(|c| c.starts_with("text/plain")), "[{iso:?}] {ct:?}");
        assert_eq!(body, "hello");
    });
}

fn openapi_document(h: &HostProc) -> Value {
    let body =
        http().get(&format!("{}/openapi.json", h.base)).call().expect("openapi").into_body().read_to_string().unwrap();
    serde_json::from_str(&body).expect("openapi json")
}

/// `/openapi.json` carries the verb's type in `x-restact-verb` and documents a JSON 200.
fn the_openapi_document_shows_json_for_a_script_verb() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        assert_eq!(deploy(&h, "sp/t:oa", "function", JS_LANG, None, JS_OBJ), 201);
        assert_eq!(deploy(&h, "sp/t:oahtml", "function", JS_LANG, Some("text/html"), JS_OBJ), 201);
        let doc = openapi_document(&h);
        let op = |route: &str| {
            doc["paths"]
                .as_object()
                .expect("paths")
                .values()
                .flat_map(|p| p.as_object().into_iter().flat_map(|m| m.values()))
                .find(|o| {
                    o["x-restact-verb"]["name"] == route.rsplit(':').next().unwrap()
                        && o["operationId"].as_str().is_some_and(|id| id.contains(&route.replace(['/', ':'], "_")))
                })
                .unwrap_or_else(|| panic!("{route} is not in /openapi.json"))
                .clone()
        };
        let json_op = op("sp/t:oa");
        assert_eq!(json_op["x-restact-verb"]["produces"], JSON, "[{iso:?}] the descriptor carries the default");
        assert_eq!(
            op("sp/t:oahtml")["x-restact-verb"]["produces"],
            "text/html",
            "[{iso:?}] an explicit type still wins"
        );
    });
}

/// The default is a type an HTTP script may set itself, and it leaves `httpVerb.produces` with the script.
fn an_http_shaped_script_may_set_the_default_type() {
    let Some(wasm) = word_count() else { return };
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        let route = "sp/t:httpset";
        let src = r#"function handle(input){ return {status: 200, headers: {'content-type': 'application/json'}, body: '{"a":1}'}; }"#;
        let url =
            format!("{}/act/modules?verb={}&kind=function&lang={JS_LANG}&http=true&wall_ms=30000", h.base, enc(route));
        assert_eq!(status_of(http().post(&url).header("Content-Type", JS_LANG).send(src)), 201, "[{iso:?}] deploy");
        let (st, ct, body) = invoke(&h, "GET", route);
        assert_eq!(st, 200, "[{iso:?}] the default is a listed type: {body}");
        assert!(ct.as_deref().is_some_and(|c| c.starts_with(JSON)), "[{iso:?}] answers {JSON}: {ct:?}");

        assert_eq!(put_code(&h, route, WASM, &wasm) / 100, 2, "[{iso:?}] PUT a component");
        let d = descriptor(&h, route);
        let listed = d["httpVerb"]["produces"].as_array().unwrap_or_else(|| panic!("[{iso:?}] still HTTP-shaped: {d}"));
        assert!(!listed.iter().any(|t| t == JSON), "[{iso:?}] the script's default is gone: {d}");
        assert_answers(&h, route, None, &format!("[{iso:?}] a component over an HTTP script"));
    });
}

/// An HTTP-shaped script verb with no `produces` leads `httpVerb.produces` with JSON and answers that type.
fn an_http_shaped_script_verb_without_produces_answers_json() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[]) else { return };
        let route = "sp/t:httpjs";
        let src = r#"function handle(input){ return {status: 200, body: '{"a":1}'}; }"#;
        let url =
            format!("{}/act/modules?verb={}&kind=function&lang={JS_LANG}&http=true&wall_ms=30000", h.base, enc(route));
        assert_eq!(status_of(http().post(&url).header("Content-Type", JS_LANG).send(src)), 201, "[{iso:?}] deploy");
        let d = descriptor(&h, route);
        assert_eq!(d["produces"], JSON, "[{iso:?}] the descriptor carries the default: {d}");
        assert_eq!(d["httpVerb"]["produces"][0], JSON, "[{iso:?}] httpVerb.produces leads with JSON: {d}");
        let (st, ct, body) = invoke(&h, "GET", route);
        assert_eq!(st, 200, "[{iso:?}] {body}");
        assert!(ct.as_deref().is_some_and(|c| c.starts_with(JSON)), "[{iso:?}] answers {JSON}: {ct:?}");
        assert_eq!(body, r#"{"a":1}"#);
    });
}

fn mcp_call(h: &HostProc, name: &str, arguments: Value) -> Value {
    let body =
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
    let r = http()
        .post(&format!("{}/mcp", h.base))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .send(body.to_string())
        .expect("/mcp");
    let text = r.into_body().read_to_string().expect("mcp body");
    let text = text.lines().find_map(|l| l.strip_prefix("data:")).map(str::trim).unwrap_or(&text).to_string();
    serde_json::from_str::<Value>(&text).unwrap_or_else(|e| panic!("mcp reply is not JSON ({e}): {text}"))["result"]
        .clone()
}

/// The facet lists the declaration and hands the object back as structured content.
fn the_mcp_facet_treats_a_script_verb_answer_as_json() {
    crate::batch::each(&BACKENDS, |iso| {
        let Some(h) = start(iso, &[("RESTACT_MCP", "1")]) else { return };
        assert_eq!(deploy(&h, "sp/t:mcp", "function", JS_LANG, None, JS_OBJ), 201);
        let listed = mcp_call(&h, "list_verbs", json!({}));
        let entry = listed["structuredContent"]["verbs"]
            .as_array()
            .expect("list_verbs verbs")
            .iter()
            .find(|v| v["route"] == "sp/t:mcp")
            .unwrap_or_else(|| panic!("sp/t:mcp is not listed: {listed}"))
            .clone();
        assert_eq!(entry["verb"]["produces"], JSON, "[{iso:?}] list_verbs carries the default: {entry}");
        let r = mcp_call(&h, "call_function", json!({"route": "sp/t:mcp"}));
        assert_eq!(r["isError"], false, "[{iso:?}] {r}");
        assert_eq!(r["structuredContent"], json!({"a": 1}), "[{iso:?}] {r}");
    });
}

/// A component whose `invoke` always answers `body`.
fn constant_component(body: &str) -> Vec<u8> {
    let data: String = body.bytes().map(|b| format!("\\{b:02x}")).collect();
    let len = body.len();
    wat::parse_str(format!(
        r#"(component
  (core module $m
    (memory (export "memory") 1)
    (data (i32.const 1024) "{data}")
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096)
    (func (export "invoke") (param i32 i32) (result i32)
      i32.const 256 i32.const 0 i32.store
      i32.const 260 i32.const 1024 i32.store
      i32.const 264 i32.const {len} i32.store
      i32.const 256))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#
    ))
    .expect("the component is valid WAT")
}

/// A component that declares no type is text at the facet even when its body parses as JSON, escapes unread; the same
/// code with `produces=application/json` is structured.
fn the_mcp_facet_never_reads_an_undeclared_component_answer_as_json() {
    let body = r#"{ "word" : "\u0062anned" }"#;
    let wasm = constant_component(body);
    crate::batch::each(&BACKENDS, |iso| {
        let mut env = vec![("RESTACT_MCP", "1")];
        if let Some(i) = iso {
            env.push(("RESTACT_ISOLATION", i));
        }
        let h = HostProc::start(&env);
        for (route, produces) in [("sp/t:bare", ""), ("sp/t:typed", "&produces=application/json")] {
            let url = format!("{}/act/modules?verb={route}&kind=function&wall_ms=30000{produces}", h.base);
            assert_eq!(status_of(http().post(&url).header("Content-Type", WASM).send(&wasm[..])), 201, "[{iso:?}]");
            let (st, _, answered) = invoke(&h, "GET", route);
            assert_eq!((st, answered.as_str()), (200, body), "[{iso:?}] {route} over HTTP");
        }
        let r = mcp_call(&h, "call_function", json!({"route": "sp/t:bare"}));
        assert_eq!(r["isError"], false, "[{iso:?}] {r}");
        assert!(r.get("structuredContent").is_none(), "[{iso:?}] {r}");
        assert_eq!(r["content"], json!([{"type": "text", "text": body}]), "[{iso:?}] {r}");
        let r = mcp_call(&h, "call_function", json!({"route": "sp/t:typed"}));
        assert_eq!(r["structuredContent"], json!({"word": "banned"}), "[{iso:?}] {r}");
        assert_eq!(r["content"], json!([{"type": "text", "text": body}]), "[{iso:?}] {r}");
    });
}

#[test]
fn script_produces_default_2201_batch_01() {
    batch!(
        a_javascript_deploy_without_produces_declares_json,
        a_python_deploy_without_produces_declares_json,
        an_explicit_produces_wins_over_the_script_default,
    );
}

#[test]
fn script_produces_default_2201_batch_02() {
    batch!(
        a_redeploy_without_produces_redeclares_the_default,
        put_code_preserves_a_declaration,
        a_wasm_deploy_without_produces_keeps_the_octet_stream_fallback,
    );
}

#[test]
fn script_produces_default_2201_batch_04() {
    batch!(
        an_undeclared_type_follows_the_code,
        a_policy_write_does_not_declare_the_default,
        a_declared_type_survives_a_change_of_language,
        an_http_shaped_script_may_set_the_default_type,
    );
}

#[test]
fn script_produces_default_2201_batch_03() {
    batch!(
        a_script_verb_that_returns_an_object_answers_application_json,
        an_explicit_text_type_is_what_the_response_carries,
        the_openapi_document_shows_json_for_a_script_verb,
        the_mcp_facet_treats_a_script_verb_answer_as_json,
        the_mcp_facet_never_reads_an_undeclared_component_answer_as_json,
        an_http_shaped_script_verb_without_produces_answers_json,
    );
}
