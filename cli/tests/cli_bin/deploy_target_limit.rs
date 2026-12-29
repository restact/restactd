//! `restact deploy` computes the encoded request target before sending: past hyper's 65,534-byte
//! limit it refuses locally, naming the limit and the largest field, and sends no upload.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, CapturedRequest, MockHost};
use std::path::PathBuf;
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");
const LIMIT: usize = 65_534;

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("restact-tgt-{tag}-{}", std::process::id()));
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

async fn host() -> MockHost {
    let mut doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
    let feats = doc["service"]["features"].as_array_mut().unwrap();
    feats.retain(|f| f != "verb-schemas");
    feats.push("verb-schemas".into());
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

/// A schema whose string value costs exactly `cost` bytes once percent-encoded (`{` is three).
fn schema_costing(cost: usize) -> String {
    format!(r#"{{"p":"{}{}"}}"#, "{".repeat(cost / 3), "x".repeat(cost % 3))
}

/// Deploys with a schema making the encoded target `target_len` bytes (a probe deploy first fixes
/// the fixed part of the target). Returns the outcome, the mock and the probe's target length.
async fn deploy_target(tag: &str, target_len: impl Fn(usize) -> usize) -> (Output, MockHost) {
    let w = Work::new(tag);
    let src = w.file("v.js", "function invoke() {}");
    let h = host().await;
    let probe = w.file("p.json", &schema_costing(0));
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--input-schema", &probe, &src]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let base = uploads(&h)[0].path.len();
    let big = w.file("big.json", &schema_costing(target_len(h.url.len()) - base));
    let out = run(&w, &h.url, &["deploy", "--verb", "e2e:v", "--kind", "action", "--input-schema", &big, &src]);
    (out, h)
}

fn assert_refused_naming_field(out: &Output, h: &MockHost) {
    let err = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(!out.status.success(), "must refuse: {err}");
    assert!(err.contains("65534") || err.contains("65,534"), "names the limit: {err}");
    assert!(err.contains("input_schema") || err.contains("input-schema"), "names the field: {err}");
    // Only the probe upload reached the host.
    assert_eq!(uploads(h).len(), 1, "no upload for the over-long deploy: {:?}", h.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_one_byte_over_the_limit_is_refused_before_any_upload() {
    let (out, h) = deploy_target("over", |_| LIMIT + 1).await;
    assert_refused_naming_field(&out, &h);
}

/// The HTTP stack counts the origin (`http://host:port`) in the same 65,534 bytes, so a target that
/// fits the server's limit can still be unsendable: it is refused the same way, not as an opaque
/// transport failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_target_the_client_stack_cannot_send_is_refused_naming_the_field() {
    let (out, h) = deploy_target("gap", |origin| LIMIT - origin + 1).await;
    assert_refused_naming_field(&out, &h);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_largest_sendable_target_goes_out_and_counts_the_encoded_length() {
    let (out, h) = deploy_target("exact", |origin| LIMIT - origin).await;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let up = uploads(&h);
    assert_eq!(up.len(), 2, "{:?}", h.requests());
    assert_eq!(up[1].path.len(), LIMIT - h.url.len(), "braces are counted as %7B, three bytes each");
}
