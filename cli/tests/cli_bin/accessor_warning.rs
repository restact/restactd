//! The `Restact-Warning` response header on a deploy, a policy write and a props write: `restact deploy`
//! and `restact put <route>/policy` or `/props` print one `warning:` line on stderr per member they know,
//! leave stdout and the exit status alone, add a `warnings` array under `--json`, and never echo
//! server text they do not recognise.
//!
//! Drives the real binary against a request-capturing mock host.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const KNOWN: &str = "accessor-read-boundary;verb=get;target=instance";

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("restact-warn-{tag}-{}", std::process::id()));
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

/// A host whose write replies carry `warning` as `Restact-Warning` (none when `None`).
async fn host(warning: Option<String>) -> MockHost {
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            return json_reply(200, &serde_json::from_str(DISCOVERY).unwrap());
        }
        let header = warning.as_ref().map(|w| format!("restact-warning: {w}\r\n")).unwrap_or_default();
        if req.method == "PUT" {
            (204, header, Vec::new())
        } else {
            (201, format!("content-type: application/json\r\n{header}"), b"{}".to_vec())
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

fn deploy(work: &Work, url: &str, extra: &[&str]) -> Output {
    let src = work.file("v.js", b"function invoke(i) { return 1; }");
    let mut args = vec!["deploy", "--verb", "demo:get", "--kind", "action"];
    args.extend_from_slice(extra);
    args.push(&src);
    run(work, url, &args)
}

fn put_policy(work: &Work, url: &str, extra: &[&str]) -> Output {
    let body = work.file("p.json", br#"{"execute":["owner"]}"#);
    let mut args = vec!["put", "demo:get/policy"];
    args.extend_from_slice(extra);
    args.push(&body);
    run(work, url, &args)
}

fn warning_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stderr).lines().filter(|l| l.starts_with("warning:")).map(str::to_string).collect()
}

fn ok(out: &Output) {
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
}

fn json_out(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {}", String::from_utf8_lossy(&out.stdout)))
}

#[tokio::test(flavor = "multi_thread")]
async fn deploy_prints_one_warning_line_and_stdout_and_status_are_unchanged() {
    let w = Work::new("deploy");
    let plain = deploy(&w, &host(None).await.url, &[]);
    let warned = deploy(&w, &host(Some(KNOWN.into())).await.url, &[]);
    ok(&warned);
    let lines = warning_lines(&warned);
    assert_eq!(lines.len(), 1, "stderr: {}", String::from_utf8_lossy(&warned.stderr));
    assert!(lines[0].contains("accessor"), "{}", lines[0]);
    assert_eq!(warned.stdout, plain.stdout, "stdout is the same with and without the header");
    assert_eq!(warned.status.code(), plain.status.code());
}

#[tokio::test(flavor = "multi_thread")]
async fn deploy_without_the_header_prints_no_warning() {
    let w = Work::new("deploy-none");
    let out = deploy(&w, &host(None).await.url, &[]);
    ok(&out);
    assert!(warning_lines(&out).is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test(flavor = "multi_thread")]
async fn deploy_json_gains_a_warnings_array_only_when_the_header_is_present() {
    let w = Work::new("deploy-json");
    let warned = deploy(&w, &host(Some(KNOWN.into())).await.url, &["--json"]);
    ok(&warned);
    assert_eq!(
        json_out(&warned)["warnings"],
        json!([{"code": "accessor-read-boundary", "verb": "get", "target": "instance"}])
    );
    let plain = deploy(&w, &host(None).await.url, &["--json"]);
    ok(&plain);
    assert!(
        json_out(&plain).get("warnings").is_none(),
        "no header, no member: {}",
        String::from_utf8_lossy(&plain.stdout)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn policy_put_prints_the_warning_and_json_carries_it() {
    let w = Work::new("policy");
    let warned = put_policy(&w, &host(Some(KNOWN.into())).await.url, &[]);
    ok(&warned);
    assert_eq!(warning_lines(&warned).len(), 1, "{}", String::from_utf8_lossy(&warned.stderr));

    let json = put_policy(&w, &host(Some(KNOWN.into())).await.url, &["--json"]);
    ok(&json);
    assert_eq!(
        json_out(&json)["warnings"],
        json!([{"code": "accessor-read-boundary", "verb": "get", "target": "instance"}])
    );

    let plain = put_policy(&w, &host(None).await.url, &["--json"]);
    ok(&plain);
    assert!(warning_lines(&plain).is_empty());
    assert!(json_out(&plain).get("warnings").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_known_member_of_a_list_is_reported() {
    let w = Work::new("mixed");
    let value = format!("future-warning;x=1, {}", "accessor-read-boundary;verb=list;target=object");
    let out = deploy(&w, &host(Some(value)).await.url, &["--json"]);
    ok(&out);
    assert_eq!(
        json_out(&out)["warnings"],
        json!([{"code": "accessor-read-boundary", "verb": "list", "target": "object"}])
    );
}

/// A later host may add parameters; a released client keeps showing what it knows.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_parameter_keeps_the_warning() {
    let w = Work::new("param");
    let value = "accessor-read-boundary;verb=get;target=object;flag;note=\"a;b\"".to_string();
    let out = deploy(&w, &host(Some(value)).await.url, &[]);
    ok(&out);
    assert_eq!(warning_lines(&out).len(), 1);
}

/// Hostile or unknown values print nothing the server chose: no raw text, no unbounded line.
#[tokio::test(flavor = "multi_thread")]
async fn hostile_header_values_are_never_echoed() {
    let w = Work::new("hostile");
    let long = format!("accessor-read-boundary;verb=get;target={}", "A".repeat(2048));
    let cases: Vec<(&str, String, &str)> = vec![
        ("quoted string member", "\"\u{0}pwned-quoted\"".replace('\u{0}', ""), "pwned-quoted"),
        ("unknown token", "pwned-unknown;verb=get".to_string(), "pwned-unknown"),
        ("unknown verb value", "accessor-read-boundary;verb=pwned-verb;target=object".to_string(), "pwned-verb"),
        ("unknown target value", "accessor-read-boundary;verb=get;target=pwned-target".to_string(), "pwned-target"),
        ("2 KiB value", long, "AAAAAAAA"),
    ];
    for (name, value, needle) in cases {
        let h = host(Some(value)).await;
        for out in [deploy(&w, &h.url, &[]), put_policy(&w, &h.url, &[]), deploy(&w, &h.url, &["--json"])] {
            ok(&out);
            let all = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(!all.contains(needle), "{name}: server text echoed: {all}");
            for line in warning_lines(&out) {
                assert!(line.len() < 400, "{name}: unbounded warning line ({} bytes)", line.len());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_props_put_prints_the_overlap_warning_and_json_carries_it() {
    let w = Work::new("props");
    let body = w.file("props.json", br#"{"dataProperties":[{"name":"note"}]}"#);
    let host = host(Some("property-overlap".into())).await;
    let warned = run(&w, &host.url, &["put", "demo:get/props", &body]);
    ok(&warned);
    let lines = warning_lines(&warned);
    assert_eq!(lines.len(), 1, "stderr: {}", String::from_utf8_lossy(&warned.stderr));
    assert!(lines[0].contains("propertyOverlaps"), "names where the overlaps are listed: {}", lines[0]);
    assert!(warned.stdout.is_empty(), "{}", String::from_utf8_lossy(&warned.stdout));

    let json = run(&w, &host.url, &["put", "demo:get/props", "--json", &body]);
    ok(&json);
    assert_eq!(json_out(&json)["warnings"], json!([{"code": "property-overlap"}]));
}
