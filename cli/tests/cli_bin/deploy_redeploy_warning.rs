//! A `restact deploy` without `--update` re-declares the whole descriptor, so every option it leaves
//! out is reset on the host. Before such a deploy the client reads the route's current descriptor
//! (`GET /act/<route>/meta`) and prints one `warning:` line naming the flags that would be cleared.
//! The read never blocks the deploy: a 404 or a failure means no warning.
//!
//! Drives the real binary against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, MockHost};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const META: &str = "/act/e2e:v/meta";

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!(
            "restact-redeploy-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Work(dir)
    }
    fn file(&self, name: &str, content: &[u8]) -> String {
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

/// The route's stored descriptor with calls, requires, description and fuel all set.
fn descriptor() -> Value {
    json!({"route": "e2e:v", "verb": {
        "name": "v", "kind": "function", "binding": "none", "sourceMediaType": "text/javascript",
        "callGraph": [{"verb": "e2e:w", "kind": "function"}],
        "requiresFeatures": ["verb-schemas"],
        "description": "stored description",
        "capabilities": {"interfaces": [], "maxComputeUnits": 7000000, "maxDurationSeconds": 2.0,
            "maxMemoryBytes": 33554432, "networkAccess": "none", "world": "plugin"}}})
}

fn discovery() -> Value {
    let mut d: Value = serde_json::from_str(DISCOVERY).unwrap();
    d["service"]["features"].as_array_mut().unwrap().push(json!("verb-conditional-requests"));
    d
}

/// A host whose descriptor read answers `meta` (or the given problem); every write succeeds.
async fn host(meta: Option<Reply>) -> MockHost {
    host_with(meta, discovery()).await
}

async fn host_with(meta: Option<Reply>, disco: Value) -> MockHost {
    mock_router(move |req| {
        let path = req.path.split('?').next().unwrap_or("");
        if path.starts_with("/.well-known/restact") {
            json_reply(200, &disco)
        } else if req.method == "GET" && path == META {
            match &meta {
                Some(Reply::Json(v)) => json_reply(200, v),
                Some(Reply::Status(s)) => problem_reply(*s, "mock"),
                None => problem_reply(404, "no such verb"),
            }
        } else if req.method == "PUT" {
            (204, String::new(), Vec::new())
        } else {
            json_reply(201, &json!({}))
        }
    })
    .await
}

enum Reply {
    Json(Value),
    Status(u16),
}

fn run(w: &Work, url: &str, extra: &[&str]) -> Output {
    run_file(w, url, extra, &w.file("v.js", b"function invoke(i) { return {}; }"))
}

fn run_file(w: &Work, url: &str, extra: &[&str], src: &str) -> Output {
    let mut args = vec!["deploy", "--verb", "e2e:v"];
    args.extend_from_slice(extra);
    args.push(src);
    Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &w.0)
        .env("RESTACT_CONFIG", w.0.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap()
}

fn warning_lines(o: &Output) -> Vec<String> {
    String::from_utf8_lossy(&o.stderr).lines().filter(|l| l.starts_with("warning:")).map(str::to_string).collect()
}

fn meta_reads(h: &MockHost) -> usize {
    h.requests().iter().filter(|r| r.method == "GET" && r.path.split('?').next() == Some(META)).count()
}

fn deploy_posts(h: &MockHost) -> usize {
    h.requests().iter().filter(|r| r.method == "POST" && r.path.starts_with("/act/modules")).count()
}

fn deployed(o: &Output) {
    assert!(o.status.success(), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "deployed e2e:v\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redeploy_that_leaves_options_out_warns_naming_each_flag_and_still_deploys() {
    let w = Work::new("warn");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let out = run(&w, &h.url, &["--kind", "action"]);
    assert_eq!(meta_reads(&h), 1, "the current descriptor must be read: {:?}", h.requests());
    deployed(&out);
    assert_eq!(deploy_posts(&h), 1);
    let lines = warning_lines(&out);
    assert_eq!(lines.len(), 1, "one warning line: {}", String::from_utf8_lossy(&out.stderr));
    for flag in ["--calls", "--requires", "--description", "--fuel"] {
        assert!(lines[0].contains(flag), "the warning must name {flag}: {}", lines[0]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_warning_names_only_the_options_the_deploy_leaves_out() {
    let w = Work::new("partial");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let out = run(&w, &h.url, &["--kind", "action", "--calls", "e2e:w", "--requires", "verb-schemas"]);
    deployed(&out);
    let lines = warning_lines(&out);
    assert_eq!(lines.len(), 1, "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(lines[0].contains("--description") && lines[0].contains("--fuel"), "{}", lines[0]);
    assert!(!lines[0].contains("--calls") && !lines[0].contains("--requires"), "{}", lines[0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_that_passes_every_stored_option_prints_no_warning() {
    let w = Work::new("all");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let out = run(
        &w,
        &h.url,
        &[
            "--kind",
            "function",
            "--calls",
            "e2e:w",
            "--requires",
            "verb-schemas",
            "--description",
            "d",
            "--fuel",
            "7000000",
        ],
    );
    assert_eq!(meta_reads(&h), 1, "the read is what makes the silence meaningful");
    deployed(&out);
    assert!(warning_lines(&out).is_empty(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_route_404_prints_no_warning_and_deploys() {
    let w = Work::new("new");
    let h = host(None).await;
    let out = run(&w, &h.url, &["--kind", "action"]);
    assert_eq!(meta_reads(&h), 1, "the read must have happened and answered 404");
    deployed(&out);
    assert!(warning_lines(&out).is_empty(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(deploy_posts(&h), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_read_deploys_without_a_warning() {
    for status in [500u16, 403] {
        let w = Work::new(&format!("fail{status}"));
        let h = host(Some(Reply::Status(status))).await;
        let out = run(&w, &h.url, &["--kind", "action"]);
        assert_eq!(meta_reads(&h), 1, "{status}: the read must have happened");
        deployed(&out);
        assert!(warning_lines(&out).is_empty(), "{status}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(deploy_posts(&h), 1, "{status}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn update_and_create_only_make_no_descriptor_read() {
    let w = Work::new("noread");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let upd = run(&w, &h.url, &["--update"]);
    assert!(upd.status.success(), "stderr: {}", String::from_utf8_lossy(&upd.stderr));
    assert!(h.requests().iter().any(|r| r.method == "PUT"), "the update PUT must have been sent");
    let co = run(&w, &h.url, &["--kind", "action", "--create-only"]);
    deployed(&co);
    assert_eq!(deploy_posts(&h), 1, "the create-only POST must have been sent");
    assert_eq!(meta_reads(&h), 0, "neither form reads the descriptor: {:?}", h.requests());
    assert!(warning_lines(&upd).is_empty() && warning_lines(&co).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn json_carries_the_warning_as_a_coded_object() {
    let w = Work::new("json");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let out = run(&w, &h.url, &["--kind", "action", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(meta_reads(&h), 1);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let list = doc["warnings"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{doc}");
    assert_eq!(list[0]["code"], "redeploy-clears-options", "{doc}");
    assert_eq!(list[0]["verb"], "e2e:v", "{doc}");
    let named: Vec<&str> = list[0]["options"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    for flag in ["--calls", "--requires", "--description", "--fuel"] {
        assert!(named.contains(&flag), "options must name {flag}: {doc}");
    }
    assert!(!named.contains(&"--kind"), "a deploy always states its kind: {doc}");
    assert!(list[0].as_object().unwrap().len() == 3, "only code, verb and options: {doc}");
    let clean = run(&w, &host(None).await.url, &["--kind", "action", "--json"]);
    let doc: Value = serde_json::from_slice(&clean.stdout).unwrap();
    assert!(doc.get("warnings").is_none(), "no stored options, no member: {doc}");
}

/// The warning for a stored function descriptor with `stored` merged in, deployed again as a function.
fn warned_flags(stored: Value, extra: &[&str]) -> String {
    let mut args = vec!["--kind", "function"];
    args.extend_from_slice(extra);
    warned_flags_raw(stored, &args, discovery())
}

fn warned_flags_raw(stored: Value, extra: &[&str], disco: Value) -> String {
    let w = Work::new("flags");
    let mut desc = json!({"route": "e2e:v", "verb": {"name": "v", "kind": "function", "binding": "none",
        "sourceMediaType": "text/javascript", "callGraph": []}});
    for (k, v) in stored.as_object().unwrap() {
        desc["verb"][k] = v.clone();
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let h = rt.block_on(host_with(Some(Reply::Json(desc)), disco));
    let out = run(&w, &h.url, extra);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let lines = warning_lines(&out);
    assert!(lines.len() <= 1, "{lines:?}");
    lines.into_iter().next().unwrap_or_default()
}

#[test]
fn runs_as_produces_and_a_schema_are_named_when_left_out() {
    let stored = json!({"runsAs": "owner", "produces": "text/html", "inputSchema": {"type": "object"}});
    let line = warned_flags(stored.clone(), &[]);
    for flag in ["--runs-as", "--produces", "--input-schema"] {
        assert!(line.contains(flag), "{flag}: {line}");
    }
    assert!(!line.contains("--output-schema"), "{line}");
    let line = warned_flags(stored, &["--runs-as", "caller", "--produces", "text/plain"]);
    assert!(!line.contains("--runs-as") && !line.contains("--produces") && line.contains("--input-schema"), "{line}");
}

#[test]
fn a_scripts_application_json_is_its_default_so_no_produces_is_named() {
    for language in ["text/javascript", "text/x-python"] {
        let line = warned_flags(json!({"sourceMediaType": language, "produces": "application/json"}), &[]);
        assert_eq!(line, "", "{language}");
        for declared in ["application/json; charset=utf-8", "Application/JSON", "application/problem+json", "text/html"]
        {
            let line = warned_flags(json!({"sourceMediaType": language, "produces": declared}), &[]);
            assert!(line.contains("--produces"), "{language} {declared}: {line}");
        }
    }
    let line = warned_flags(json!({"sourceMediaType": "application/wasm", "produces": "application/json"}), &[]);
    assert!(line.contains("--produces"), "a component has no such default: {line}");
    let http = json!({"produces": "application/json", "httpVerb": {"requestHeaders": [],
        "produces": ["application/json", "text/csv"], "redirects": "none"}});
    let line = warned_flags(http, &[]);
    assert!(line.contains("--http-produces"), "an HTTP verb's further types are still named: {line}");
    assert!(!line.contains("--produces"), "{line}");
}

/// The stored type is JSON either way; only the new code decides whether the answers keep it.
#[tokio::test(flavor = "multi_thread")]
async fn a_component_over_a_script_still_names_produces_and_a_script_does_not() {
    let w = Work::new("component");
    let desc = json!({"route": "e2e:v", "verb": {"name": "v", "kind": "function", "binding": "none",
        "sourceMediaType": "text/javascript", "callGraph": [], "produces": "application/json"}});
    let mut disco = discovery();
    disco["service"]["acceptedSourceLanguages"] = json!(["application/wasm", "text/javascript", "text/x-python"]);
    let h = host_with(Some(Reply::Json(desc)), disco).await;
    let new_code = [("v.wasm", true), ("v.js", false), ("v.py", false)];
    for (name, warned) in new_code {
        let src = w.file(name, b"\0asm\x0d\0\x01\0");
        let out = run_file(&w, &h.url, &["--kind", "function"], &src);
        deployed(&out);
        assert_eq!(warning_lines(&out).iter().any(|l| l.contains("--produces")), warned, "{name}: {out:?}");
        let out = run_file(&w, &h.url, &["--kind", "function", "--json"], &src);
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let options = doc["warnings"][0]["options"].as_array().cloned().unwrap_or_default();
        assert_eq!(options.contains(&json!("--produces")), warned, "{name}: {doc}");
    }
}

#[test]
fn an_http_verb_names_its_http_flags() {
    let stored = json!({"produces": "text/html", "httpVerb": {"requestHeaders": ["X-A"],
        "produces": ["text/html", "text/csv"], "redirects": "same-origin"}});
    let line = warned_flags(stored.clone(), &[]);
    for flag in ["--http", "--request-header", "--http-produces", "--redirects"] {
        assert!(line.contains(flag), "{flag}: {line}");
    }
    let only_own = json!({"produces": "text/html", "httpVerb": {"requestHeaders": [],
        "produces": ["text/html"], "redirects": "none"}});
    let line = warned_flags(only_own, &[]);
    assert!(line.contains("--http") && !line.contains("--http-produces") && !line.contains("--redirects"), "{line}");
}

#[test]
fn a_stored_request_query_is_named_unless_the_redeploy_passes_it() {
    let stored = json!({"produces": "text/html", "httpVerb": {"requestHeaders": [],
        "produces": ["text/html"], "redirects": "none", "requestQuery": ["page", "*"]}});
    let mut disco = discovery();
    let feats = disco["service"]["features"].as_array_mut().unwrap();
    feats.push(json!("verb-http-handler"));
    feats.push(json!("verb-http-query"));
    let line = warned_flags_raw(stored.clone(), &["--kind", "function", "--http"], disco.clone());
    assert!(line.contains("--request-query"), "a redeploy resets the declaration: {line}");
    let line =
        warned_flags_raw(stored.clone(), &["--kind", "function", "--http", "--request-query", "page"], disco.clone());
    assert!(!line.contains("--request-query"), "{line}");
    let only_own = json!({"produces": "text/html", "httpVerb": {"requestHeaders": [],
        "produces": ["text/html"], "redirects": "none"}});
    let line = warned_flags_raw(only_own, &["--kind", "function", "--http"], disco);
    assert!(!line.contains("--request-query"), "nothing stored, nothing to name: {line}");
}

#[test]
fn limits_at_the_servers_defaults_are_not_named_and_changed_ones_are() {
    let line = warned_flags(
        json!({"capabilities": {"maxComputeUnits": 200000000, "maxMemoryBytes": 33554432, "maxDurationSeconds": 2.0}}),
        &[],
    );
    assert_eq!(line, "", "defaults are the redeploy's own result: {line}");
    let line = warned_flags(
        json!({"capabilities": {"maxComputeUnits": 1, "maxMemoryBytes": 1048576, "maxDurationSeconds": 0.5}}),
        &["--fuel", "1"],
    );
    assert!(line.contains("--mem-mb") && line.contains("--wall-ms") && !line.contains("--fuel"), "{line}");
}

#[test]
fn a_stated_change_of_kind_is_no_cleared_option() {
    for (stored, sent) in
        [("function", "function"), ("function", "action"), ("action", "function"), ("action", "action")]
    {
        let line = warned_flags_raw(json!({"kind": stored}), &["--kind", sent], discovery());
        assert_eq!(line, "", "{stored} to {sent}: {line}");
    }
}

#[test]
fn a_withheld_capability_names_no_flag_since_a_redeploy_keeps_the_stored_grant() {
    let host_only = json!({"capabilities": {"interfaces": ["rest-act:plugin/host", "rest-act:plugin/identity"]}});
    assert_eq!(warned_flags(host_only, &[]), "");
    let python = json!({"sourceMediaType": "text/x-python",
        "capabilities": {"interfaces": ["rest-act:plugin/host"]}});
    assert_eq!(warned_flags(python, &[]), "");
}

#[test]
fn a_verify_gated_verb_keeps_its_http_declaration_so_no_http_flag_is_named() {
    let stored = json!({"produces": "text/html", "httpVerb": {"verify": {"scheme": "github"},
        "requestHeaders": ["X-A"], "produces": ["text/html", "text/csv"], "redirects": "same-origin"}});
    let line = warned_flags(stored, &[]);
    assert!(line.contains("--produces"), "the other options are still named: {line}");
    for flag in ["--http", "--request-header", "--redirects"] {
        assert!(!line.contains(flag), "{flag}: {line}");
    }
}

#[test]
fn a_verify_gated_verb_redeployed_with_http_names_the_http_options_it_leaves_out() {
    // A deploy that states --http replaces the stored declaration; only the gate is kept.
    let stored = json!({"produces": "text/html", "httpVerb": {"verify": {"scheme": "github"},
        "requestHeaders": ["X-A"], "produces": ["text/html", "text/csv"], "redirects": "same-origin"}});
    let mut disco = discovery();
    disco["service"]["features"].as_array_mut().unwrap().push(json!("verb-http-handler"));
    let line = warned_flags_raw(stored, &["--kind", "function", "--http"], disco);
    for flag in ["--request-header", "--http-produces", "--redirects"] {
        assert!(line.contains(flag), "{flag}: {line}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_descriptor_for_another_route_is_not_a_verb_this_deploy_replaces() {
    // /meta resolves up the ancestry: a deploy at a more specific route shadows the ancestor's verb.
    for route in ["{id}:v", "x/{id}:v", ":v"] {
        let w = Work::new("ancestor");
        let mut d = descriptor();
        d["route"] = json!(route);
        let h = host(Some(Reply::Json(d))).await;
        let out = run(&w, &h.url, &["--kind", "action"]);
        assert_eq!(meta_reads(&h), 1, "{route}");
        deployed(&out);
        assert!(warning_lines(&out).is_empty(), "{route}: {}", String::from_utf8_lossy(&out.stderr));
        let out = run(&w, &h.url, &["--kind", "action", "--json"]);
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(doc.get("warnings").is_none(), "{route}: {doc}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wildcard_spelling_of_the_same_route_still_warns() {
    let w = Work::new("canon");
    let mut d = descriptor();
    d["route"] = json!("//e2e:v");
    let h = host(Some(Reply::Json(d))).await;
    let out = run(&w, &h.url, &["--kind", "action"]);
    assert_eq!(warning_lines(&out).len(), 1, "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_json_warning_comes_ahead_of_the_hosts_own() {
    let w = Work::new("order");
    let h = mock_router(|req| {
        let path = req.path.split('?').next().unwrap_or("");
        if path.starts_with("/.well-known/restact") {
            json_reply(200, &discovery())
        } else if req.method == "GET" && path == META {
            json_reply(200, &descriptor())
        } else {
            (
                201,
                "content-type: application/json\r\nrestact-warning: accessor-read-boundary;verb=get;target=instance\r\n"
                    .to_string(),
                b"{}".to_vec(),
            )
        }
    })
    .await;
    let out = run(&w, &h.url, &["--kind", "action", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let list = doc["warnings"].as_array().unwrap();
    assert_eq!(list.len(), 2, "{doc}");
    assert_eq!(list[0]["code"], "redeploy-clears-options", "{doc}");
    assert_eq!(list[1]["code"], "accessor-read-boundary", "{doc}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_request_target_limit_is_inclusive_at_65534_bytes() {
    let h = host(None).await;
    let w = Work::new("boundary");
    let out = run(&w, &h.url, &["--kind", "action", "--description", "d"]);
    deployed(&out);
    let probe = h.requests().iter().find(|r| r.method == "POST").unwrap().path.len();
    let origin = restact::cmdargs::wire_origin(&h.url).len();
    let fits = restact::cmdargs::MAX_REQUEST_TARGET - origin - probe + 1;
    let ok = run(&w, &h.url, &["--kind", "action", "--description", &"d".repeat(fits)]);
    deployed(&ok);
    let over = run(&w, &h.url, &["--kind", "action", "--description", &"d".repeat(fits + 1)]);
    assert_eq!(over.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&over.stderr));
    assert_eq!(deploy_posts(&h), 2, "only the two that fit were sent");
}

#[test]
fn a_server_without_default_capabilities_leaves_the_limits_out() {
    let mut disco = discovery();
    disco["service"].as_object_mut().unwrap().remove("defaultCapabilities");
    let stored = json!({"capabilities": {"maxComputeUnits": 1, "maxMemoryBytes": 1048576, "maxDurationSeconds": 0.5}});
    let line = warned_flags_raw(stored, &["--kind", "function"], disco);
    assert_eq!(line, "", "the defaults are unknown, so no limit is named: {line}");
}

#[test]
fn nothing_the_host_stored_is_echoed() {
    let stored = json!({"description": "evil \u{1b}[31mred\u{1b}[0m text", "produces": "text/x-\u{1b}[1mbold"});
    let line = warned_flags(stored, &[]);
    assert!(line.contains("--description") && line.contains("--produces"), "{line}");
    assert!(!line.contains('\u{1b}') && !line.contains("evil") && !line.contains("bold"), "{line:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deploy_refused_locally_prints_no_warning_and_reads_nothing() {
    let w = Work::new("toolong");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let big = "d".repeat(70_000);
    let out = run(&w, &h.url, &["--kind", "action", "--description", &big]);
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(warning_lines(&out).is_empty(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(deploy_posts(&h), 0);
    assert_eq!(meta_reads(&h), 0, "the read comes after every local check");
}
