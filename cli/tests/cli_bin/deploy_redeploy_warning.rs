//! A `restact deploy` without `--update` re-declares the whole descriptor, so every option it leaves
//! out is reset on the host. Before such a deploy the client reads the route's current descriptor
//! (`GET /v1/<route>/meta`) and prints one `warning:` line naming the flags that would be cleared.
//! The read never blocks the deploy: a 404 or a failure means no warning.
//!
//! Drives the real binary against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, MockHost};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const META: &str = "/v1/e2e:v/meta";

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("restact-redeploy-{tag}-{}", std::process::id()));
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
    mock_router(move |req| {
        let path = req.path.split('?').next().unwrap_or("");
        if path.starts_with("/.well-known/restact") {
            json_reply(200, &discovery())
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
    let src = w.file("v.js", b"function invoke(i) { return {}; }");
    let mut args = vec!["deploy", "--verb", "e2e:v"];
    args.extend_from_slice(extra);
    args.push(&src);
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
    h.requests().iter().filter(|r| r.method == "POST" && r.path.starts_with("/v1/modules")).count()
}

fn deployed(o: &Output) {
    assert!(o.status.success(), "stderr: {}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "deployed e2e:v\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redeploy_that_leaves_options_out_warns_naming_each_flag_and_still_deploys() {
    let w = Work::new("warn");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let out = run(&w, &h.url, &[]);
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
    let out = run(&w, &h.url, &["--calls", "e2e:w", "--requires", "verb-schemas"]);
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
    let out =
        run(&w, &h.url, &["--calls", "e2e:w", "--requires", "verb-schemas", "--description", "d", "--fuel", "7000000"]);
    assert_eq!(meta_reads(&h), 1, "the read is what makes the silence meaningful");
    deployed(&out);
    assert!(warning_lines(&out).is_empty(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_route_404_prints_no_warning_and_deploys() {
    let w = Work::new("new");
    let h = host(None).await;
    let out = run(&w, &h.url, &[]);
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
        let out = run(&w, &h.url, &[]);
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
    let co = run(&w, &h.url, &["--create-only"]);
    deployed(&co);
    assert_eq!(deploy_posts(&h), 1, "the create-only POST must have been sent");
    assert_eq!(meta_reads(&h), 0, "neither form reads the descriptor: {:?}", h.requests());
    assert!(warning_lines(&upd).is_empty() && warning_lines(&co).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn json_carries_the_warning_in_the_result() {
    let w = Work::new("json");
    let h = host(Some(Reply::Json(descriptor()))).await;
    let out = run(&w, &h.url, &["--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(meta_reads(&h), 1);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = doc["warnings"].to_string();
    for flag in ["--calls", "--requires", "--description", "--fuel"] {
        assert!(text.contains(flag), "warnings must name {flag}: {doc}");
    }
    let clean = run(&w, &host(None).await.url, &["--json"]);
    let doc: Value = serde_json::from_slice(&clean.stdout).unwrap();
    assert!(doc.get("warnings").is_none(), "no stored options, no member: {doc}");
}

fn warned_flags(stored: Value, extra: &[&str]) -> String {
    let w = Work::new("flags");
    let mut desc = json!({"route": "e2e:v", "verb": {"name": "v", "kind": "function", "binding": "none",
        "sourceMediaType": "text/javascript", "callGraph": []}});
    for (k, v) in stored.as_object().unwrap() {
        desc["verb"][k] = v.clone();
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let h = rt.block_on(host(Some(Reply::Json(desc))));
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
