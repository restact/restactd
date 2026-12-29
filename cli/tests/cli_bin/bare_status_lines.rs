//! hyper answers an over-long URL (414) and over-large headers (431) with no body, so the client
//! is the only place a caller gets an explanation. The client cannot tell restactd's bare status
//! from a proxy's, so each line names the server or a proxy and gives restactd's figure as data.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("../fixtures/discovery-real.json");

/// A scratch directory removed on drop, so a run leaves nothing in the temp dir.
struct Work(PathBuf);
impl Work {
    fn new(tag: &str) -> Work {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("restact-bare-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Work(dir)
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn host(status: u16, content_type: String, body: String) -> MockHost {
    let doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            (status, content_type.clone(), body.clone().into_bytes())
        }
    })
    .await
}

fn run(work: &Path, url: String, args: Vec<String>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", work)
        .env("RESTACT_CONFIG", work.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap()
}

async fn answer(status: u16, ct: &str, body: &str, deploy: bool) -> String {
    let h = host(status, ct.to_string(), body.to_string()).await;
    let url = h.url.clone();
    let work = Work::new(if deploy { "d" } else { "g" });
    let args: Vec<String> = if deploy {
        let src = work.0.join("v.js");
        std::fs::write(&src, "function invoke() {}").unwrap();
        ["deploy", "--verb", "e2e:v", "--kind", "action", src.to_str().unwrap()].map(String::from).to_vec()
    } else {
        ["get", "demo/thing"].map(String::from).to_vec()
    };
    let dir = work.0.clone();
    let out = tokio::task::spawn_blocking(move || run(&dir, url, args)).await.unwrap();
    assert!(!out.status.success());
    String::from_utf8_lossy(&out.stderr).into_owned()
}

async fn stderr(status: u16, deploy: bool) -> String {
    answer(status, "", "", deploy).await
}

fn names_both(s: &str) {
    assert!(s.contains("server or a proxy in front of it"), "{s}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_414_on_a_request_names_the_server_or_a_proxy() {
    let s = stderr(414, false).await;
    names_both(&s);
    assert!(s.contains("restactd: 64 KiB") && s.contains("request body"), "{s}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_431_names_the_server_or_a_proxy() {
    let s = stderr(431, false).await;
    names_both(&s);
    assert!(s.contains("128 KiB") && s.contains("100 header fields"), "{s}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_431_on_a_deploy_keeps_the_header_line() {
    let s = stderr(431, true).await;
    names_both(&s);
    assert!(s.contains("128 KiB") && s.contains("100 header fields"), "{s}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_414_on_a_deploy_names_the_query_string() {
    let s = stderr(414, true).await;
    names_both(&s);
    assert!(s.contains("query string") && s.contains("calls"), "{s}");
    assert!(!s.contains("request body"), "{s}");
}

/// A hostile server's 414 body reaches the terminal cleaned: no line starts at column 0 and no
/// bidi override survives, whether the body is plain text or a problem document.
#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_414_body_on_a_deploy_cannot_forge_a_line_or_reorder_text() {
    let forged = "x\nrestact: forged\n\u{202e}y";
    let problem =
        |detail: &str| serde_json::json!({"status": 414, "title": "t\u{202e}itle", "detail": detail}).to_string();
    // The third body carries a detail that starts with the bare-414 line, so it takes the rewrite
    // branch with a hostile title.
    let bare = format!("the URL is longer than the server or a proxy in front of it accepts (restactd: 64 KiB); send large input in the request body{forged}");
    let cases = [
        ("content-type: text/plain\r\n", forged.to_string()),
        ("content-type: application/problem+json\r\n", problem(forged)),
        ("content-type: application/problem+json\r\n", problem(&bare)),
    ];
    for (ct, body) in &cases {
        let s = answer(414, ct, body, true).await;
        assert!(!s.contains('\u{202e}'), "{s:?}");
        assert!(s.contains("\n  restact: forged"), "forged line must be indented: {s:?}");
        assert!(!s.lines().skip(1).any(|l| l.starts_with("restact:")), "{s:?}");
    }
}
