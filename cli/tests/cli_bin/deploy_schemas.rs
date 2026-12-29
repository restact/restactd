//! restactd#808 (task 04): `restact deploy --input-schema FILE --output-schema FILE` sends each file's
//! JSON compactly as the `input_schema` / `output_schema` query parameter of `POST /act/modules`,
//! and refuses (exit 3) before sending when discovery lacks `verb-schemas`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, CapturedRequest, MockHost};
use std::path::PathBuf;
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const PRETTY_IN: &str =
    "{\n  \"type\": \"object\",\n  \"properties\": {\n    \"n\": { \"type\": \"integer\" }\n  }\n}\n";
const PRETTY_OUT: &str = "{\n  \"type\": \"string\"\n}\n";

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("restact-808-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Work(dir)
    }
    fn file(&self, name: &str, content: &str) -> String {
        let p = self.0.join(name);
        std::fs::write(&p, content).unwrap();
        p.to_str().unwrap().to_string()
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn host(advertise: bool) -> MockHost {
    let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
    let feats = doc["service"]["features"].as_array_mut().unwrap();
    feats.retain(|f| f != "verb-schemas");
    if advertise {
        feats.push("verb-schemas".into());
    }
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            json_reply(201, &serde_json::json!({}))
        }
    })
    .await
}

fn run(work: &Work, url: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work.0)
        .env("RESTACT_CONFIG", work.0.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap()
}

fn uploads(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests().into_iter().filter(|r| r.method == "POST" || r.method == "PUT").collect()
}

/// Decoded query pairs of a captured request path.
fn query(r: &CapturedRequest) -> Vec<(String, String)> {
    let q = r.path.split_once('?').map(|(_, q)| q).unwrap_or("");
    reqwest::Url::parse(&format!("http://x/?{q}")).unwrap().query_pairs().into_owned().collect()
}

fn param(r: &CapturedRequest, k: &str) -> Option<String> {
    query(r).into_iter().find(|(n, _)| n == k).map(|(_, v)| v)
}

fn compact(s: &str) -> String {
    serde_json::to_string(&serde_json::from_str::<serde_json::Value>(s).unwrap()).unwrap()
}

fn exit_and_err(out: &Output) -> (Option<i32>, String) {
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn input_schema_is_sent_compact_in_the_modules_query() {
    let w = Work::new("in");
    let s = w.file("in.json", PRETTY_IN);
    let src = w.file("v.js", "function invoke() {}");
    let h = host(true).await;
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--input-schema", &s, &src]);
    assert!(out.status.success(), "{}", exit_and_err(&out).1);
    let up = uploads(&h);
    assert_eq!(up.len(), 1, "{up:?}");
    assert_eq!(up[0].method, "POST");
    assert!(up[0].path.starts_with("/act/modules"), "{}", up[0].path);
    assert_eq!(param(&up[0], "input_schema"), Some(compact(PRETTY_IN)));
    assert_eq!(param(&up[0], "output_schema"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn output_schema_alone_and_both_together() {
    let w = Work::new("out");
    let i = w.file("in.json", PRETTY_IN);
    let o = w.file("out.json", PRETTY_OUT);
    let src = w.file("v.js", "function invoke() {}");
    let h = host(true).await;
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--output-schema", &o, &src]);
    assert!(out.status.success(), "{}", exit_and_err(&out).1);
    let out = run(
        &w,
        &h.url,
        &["deploy", "--verb", "e2e:w", "--kind", "action", "--input-schema", &i, "--output-schema", &o, &src],
    );
    assert!(out.status.success(), "{}", exit_and_err(&out).1);
    let up = uploads(&h);
    assert_eq!(up.len(), 2, "{up:?}");
    assert_eq!(param(&up[0], "output_schema"), Some(compact(PRETTY_OUT)));
    assert_eq!(param(&up[0], "input_schema"), None);
    assert_eq!(param(&up[1], "input_schema"), Some(compact(PRETTY_IN)));
    assert_eq!(param(&up[1], "output_schema"), Some(compact(PRETTY_OUT)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_verb_schemas_is_refused_exit_3_and_nothing_is_uploaded() {
    let w = Work::new("nofeat");
    let s = w.file("in.json", PRETTY_IN);
    let src = w.file("v.js", "function invoke() {}");
    let h = host(false).await;
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--input-schema", &s, &src]);
    let (code, err) = exit_and_err(&out);
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("verb-schemas"), "stderr must name the token: {err}");
    assert!(uploads(&h).is_empty(), "nothing may be sent: {:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_json_schema_file_is_a_usage_error_naming_it() {
    let w = Work::new("badjson");
    let s = w.file("bad.json", "this is not json");
    let src = w.file("v.js", "function invoke() {}");
    let h = host(true).await;
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--output-schema", &s, &src]);
    let (code, err) = exit_and_err(&out);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("bad.json"), "stderr must name the file: {err}");
    assert!(h.requests().is_empty(), "no request at all: {:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn update_with_a_schema_flag_is_a_usage_error() {
    let w = Work::new("update");
    let s = w.file("in.json", PRETTY_IN);
    let src = w.file("v.js", "function invoke() {}");
    let h = host(true).await;
    for flag in ["--input-schema", "--output-schema"] {
        let out = run(&w, &h.url, &["deploy", "--update", "--verb", "e2e:v", flag, &s, &src]);
        let (code, err) = exit_and_err(&out);
        assert_eq!(code, Some(2), "{flag}: {err}");
        assert!(!err.contains("unexpected argument"), "flag must exist: {err}");
        assert!(err.contains("--update"), "{flag}: {err}");
    }
    assert!(h.requests().is_empty(), "no request at all: {:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schema_file_over_max_bytes_is_refused_like_the_source() {
    let w = Work::new("big");
    let s = w.file("big.json", &format!("{{\"description\": \"{}\"}}", "x".repeat(40)));
    let src = w.file("v.js", "function f() {}");
    let h = host(true).await;
    let out = run(
        &w,
        &h.url,
        &["--max-bytes", "20", "deploy", "--verb", "e2e:v", "--kind", "action", "--input-schema", &s, &src],
    );
    let (code, err) = exit_and_err(&out);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("--max-bytes"), "{err}");
    assert!(err.contains("big.json"), "{err}");
    assert!(h.requests().is_empty(), "no request at all: {:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_with_a_schema_is_gated_and_sent_like_source() {
    let w = Work::new("wasm");
    let s = w.file("in.json", PRETTY_IN);
    let src = w.file("v.wasm", "\0asm");
    let h = host(false).await;
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--input-schema", &s, &src]);
    let (code, err) = exit_and_err(&out);
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("verb-schemas"), "{err}");
    assert!(uploads(&h).is_empty(), "nothing may be sent");
    let h = host(true).await;
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--input-schema", &s, &src]);
    assert!(out.status.success(), "{}", exit_and_err(&out).1);
    let up = uploads(&h);
    assert_eq!(up.len(), 1, "{up:?}");
    assert_eq!(param(&up[0], "input_schema"), Some(compact(PRETTY_IN)));
}

#[tokio::test(flavor = "multi_thread")]
async fn description_and_input_schema_travel_together() {
    let w = Work::new("desc");
    let s = w.file("in.json", PRETTY_IN);
    let src = w.file("v.js", "function invoke() {}");
    let h = host(true).await;
    let out = run(
        &w,
        &h.url,
        &["deploy", "--verb", "e2e:v", "--kind", "action", "--description", "hello", "--input-schema", &s, &src],
    );
    assert!(out.status.success(), "{}", exit_and_err(&out).1);
    let up = uploads(&h);
    assert_eq!(up.len(), 1, "{up:?}");
    assert_eq!(param(&up[0], "description"), Some("hello".into()));
    assert_eq!(param(&up[0], "input_schema"), Some(compact(PRETTY_IN)));
}
