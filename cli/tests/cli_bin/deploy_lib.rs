//! restact#486 (T10a): `restact deploy --lib FILE` (repeatable): script libraries are sent ahead of the
//! source. Each lib, in the order given, is followed by one `\n`, then the source;
//! script tiers have no module system server-side, so the upload is the concatenation.
//!
//! Drives the real binary against a request-capturing mock host and checks the exact body sent.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use std::path::PathBuf;
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("restact-t10a-{tag}-{}", std::process::id()));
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

fn uploads(h: &MockHost) -> Vec<restact::testing::CapturedRequest> {
    h.requests()
        .into_iter()
        .filter(|r| r.method == "POST" || r.method == "PUT")
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn libs_precede_the_source_each_followed_by_a_newline_in_order() {
    let w = Work::new("order");
    let a = w.file("a.js", b"var A = 1;"); // no trailing newline: one is added
    let b = w.file("b.js", b"var B = 2;\n"); // already ends in one: another is still added
    let src = w.file("v.js", b"function invoke(i) { return A + B; }");
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["deploy", "--verb", "e2e:v", "--lib", &a, "--lib", &b, &src],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let up = uploads(&h);
    assert_eq!(up.len(), 1, "one upload expected: {up:?}");
    assert_eq!(up[0].method, "POST");
    assert_eq!(
        up[0].body,
        b"var A = 1;\nvar B = 2;\n\nfunction invoke(i) { return A + B; }".to_vec(),
        "body must be lib1 + \\n + lib2 + \\n + source, byte for byte"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn lib_works_with_update() {
    let w = Work::new("update");
    let a = w.file("a.js", b"var A = 1;");
    let src = w.file("v.js", b"function invoke(i) { return A; }");
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["deploy", "--update", "--verb", "e2e:v", "--lib", &a, &src],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let up = uploads(&h);
    assert_eq!(up.len(), 1, "{up:?}");
    assert_eq!(up[0].method, "PUT");
    assert!(up[0].path.ends_with("/code"), "{}", up[0].path);
    assert_eq!(
        up[0].body,
        b"var A = 1;\nfunction invoke(i) { return A; }".to_vec()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_lib_exits_2_naming_it_and_sends_nothing() {
    let w = Work::new("missing");
    let src = w.file("v.js", b"function invoke() {}");
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &[
            "deploy",
            "--verb",
            "e2e:v",
            "--lib",
            "/nonexistent/_lib.js",
            &src,
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("/nonexistent/_lib.js"),
        "stderr must name the lib: {err}"
    );
    assert!(uploads(&h).is_empty(), "nothing may be deployed");
}

#[tokio::test(flavor = "multi_thread")]
async fn lib_with_a_wasm_file_exits_2_and_sends_nothing() {
    let w = Work::new("wasm");
    let a = w.file("a.js", b"var A = 1;");
    let wasm = w.file("v.wasm", b"\0asm\x01\0\0\0");
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["deploy", "--verb", "e2e:v", "--lib", &a, &wasm],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("script tiers only"), "{err}");
    assert!(uploads(&h).is_empty(), "nothing may be deployed");
}

#[tokio::test(flavor = "multi_thread")]
async fn libs_and_source_together_over_max_bytes_exit_2_and_send_nothing() {
    let w = Work::new("combined-over");
    let a = w.file("a.js", b"var A = 1234567;"); // 16 bytes
    let src = w.file("v.js", b"function f() {}"); // 15 bytes: each file fits 20, the pair does not
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["--max-bytes", "20", "deploy", "--verb", "e2e:v", "--lib", &a, &src],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--max-bytes"), "{err}");
    assert!(uploads(&h).is_empty(), "nothing may be deployed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_combined_body_of_exactly_max_bytes_is_sent() {
    let w = Work::new("combined-exact");
    // The cap also bounds the discovery response (about 5 KB), so the limit sits above that.
    let a = w.file("a.js", &vec![b'a'; 3000]);
    let src = w.file("v.js", &vec![b'b'; 2999]); // 3000 + 1 + 2999 = 6000
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["--max-bytes", "6000", "deploy", "--verb", "e2e:v", "--lib", &a, &src],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let up = uploads(&h);
    assert_eq!(up.len(), 1, "{up:?}");
    assert_eq!(up[0].body.len(), 6000);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_over_max_bytes_with_no_lib_is_named_not_blamed_on_libraries() {
    let w = Work::new("src-over");
    let big = w.file("big.js", &[b'x'; 25]);
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["--max-bytes", "20", "deploy", "--verb", "e2e:v", &big],
    );
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("big.js"), "{err}");
    assert!(err.contains("--max-bytes"), "{err}");
    assert!(!err.contains("libraries"), "{err}");
    assert!(uploads(&h).is_empty(), "nothing may be deployed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_first_lib_over_max_bytes_is_named() {
    let w = Work::new("lib-over");
    let big = w.file("big.js", &[b'x'; 25]);
    let src = w.file("l15.js", &[b'y'; 15]);
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["--max-bytes", "20", "deploy", "--verb", "e2e:v", "--lib", &big, &src],
    );
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("big.js"), "{err}");
    assert!(!err.contains("l15.js"), "{err}");
    assert!(!err.contains("libraries"), "{err}");
    assert!(uploads(&h).is_empty(), "nothing may be deployed");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_newline_after_the_last_lib_counts_toward_max_bytes() {
    let w = Work::new("newline");
    let a = w.file("a.js", &vec![b'a'; 6000]); // fits the cap alone; with its newline it does not
    let src = w.file("v.js", b"");
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["--max-bytes", "6000", "deploy", "--verb", "e2e:v", "--lib", &a, &src],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("--max-bytes"));
    assert!(uploads(&h).is_empty(), "nothing may be deployed");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_remaining_budget_shrinks_with_each_lib_read() {
    let w = Work::new("budget");
    let a = w.file("a10.js", &[b'a'; 10]);
    let b = w.file("b15.js", &[b'b'; 15]); // 10 + 1 + 15 is over 20
    let s = w.file("s1.js", b"s");
    let h = host().await;
    let out = run(
        &w,
        &h.url,
        &["--max-bytes", "20", "deploy", "--verb", "e2e:v", "--lib", &a, "--lib", &b, &s],
    );
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("b15.js"), "{err}");
    assert!(!err.contains("s1.js"), "{err}");
    assert!(uploads(&h).is_empty(), "nothing may be deployed");
}
