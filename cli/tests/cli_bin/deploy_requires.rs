//! `restact deploy --requires <token,...>` sends the host's `requires` query parameter
//! (feature tokens the verb needs); `--requires ''` sends an empty `requires=` so a prior list
//! is cleared explicitly, and without the flag no parameter is sent (a POST re-declare that
//! omits it clears the list on the host).
//!
//! Drives the real binary against a request-capturing mock host and reads the query it sent.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use std::path::PathBuf;
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("restact-req-{tag}-{}", std::process::id()));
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

async fn host() -> MockHost {
    mock_router(|req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &serde_json::from_str(DISCOVERY).unwrap())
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

/// The decoded query pairs of the one `POST /v1/modules` the run sent.
fn deploy_query(h: &MockHost) -> Vec<(String, String)> {
    let posts: Vec<_> = h
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path.starts_with("/v1/modules"))
        .collect();
    assert_eq!(posts.len(), 1, "one deploy POST expected: {posts:?}");
    let q = posts[0].path.split_once('?').map_or("", |(_, q)| q);
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect()
}

fn decode(s: &str) -> String {
    let b = s.replace('+', " ").into_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = std::str::from_utf8(&b[i + 1..i + 3]).unwrap();
            out.push(u8::from_str_radix(h, 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn requires_of(q: &[(String, String)]) -> Vec<&str> {
    q.iter()
        .filter(|(k, _)| k == "requires")
        .map(|(_, v)| v.as_str())
        .collect()
}

async fn deploy_with(tag: &str, extra: &[&str]) -> (Output, Vec<(String, String)>) {
    let w = Work::new(tag);
    let src = w.file("v.js", b"function invoke(i) { return {}; }");
    let h = host().await;
    let mut args = vec!["deploy", "--verb", "e2e:v"];
    args.extend_from_slice(extra);
    args.push(&src);
    let out = run(&w, &h.url, &args);
    let q = if out.status.success() { deploy_query(&h) } else { vec![] };
    (out, q)
}

fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "deploy failed (exit {:?}): {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn requires_flag_sends_the_comma_list() {
    let (out, q) = deploy_with("list", &["--requires", "object-data-access,verb-schemas"]).await;
    ok(&out);
    assert_eq!(requires_of(&q), vec!["object-data-access,verb-schemas"], "{q:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn requires_flag_repeats_like_calls() {
    let (out, q) = deploy_with("repeat", &["--requires", "a-one", "--requires", "b-two"]).await;
    ok(&out);
    assert_eq!(requires_of(&q), vec!["a-one,b-two"], "{q:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_requires_sends_an_empty_parameter_to_clear_the_list() {
    let (out, q) = deploy_with("empty", &["--requires", ""]).await;
    ok(&out);
    assert_eq!(requires_of(&q), vec![""], "an explicit clear must send `requires=`: {q:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_flag_sends_no_requires_parameter() {
    let (out, q) = deploy_with("none", &[]).await;
    ok(&out);
    assert!(requires_of(&q).is_empty(), "{q:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn requires_is_refused_with_update_because_put_code_carries_no_declarations() {
    let w = Work::new("update");
    let src = w.file("v.js", b"function invoke(i) { return {}; }");
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["deploy", "--update", "--verb", "e2e:v", "--requires", "verb-schemas", &src],
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    // A usage refusal from the update-with-options rule, not clap rejecting an unknown flag.
    assert!(err.contains("--update") && !err.contains("unexpected argument"), "{err}");
    assert!(
        h.requests().iter().all(|r| r.method != "PUT" && r.method != "POST"),
        "nothing may be sent: {:?}",
        h.requests()
    );
}
