//! hyper answers an over-long URL (414) and over-large headers (431) with no body, so the client
//! is the only place a caller gets an explanation. The client cannot tell restactd's bare status
//! from a proxy's, so each line names the server or a proxy and gives restactd's figure as data.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, MockHost};
use std::process::{Command, Output};

const DISCOVERY: &str = include_str!("fixtures/discovery-real.json");

async fn host(status: u16) -> MockHost {
    let doc: serde_json::Value = serde_json::from_str(DISCOVERY).unwrap();
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &doc)
        } else {
            (status, String::new(), Vec::new())
        }
    })
    .await
}

fn run(url: String, args: Vec<&'static str>) -> Output {
    let work = std::env::temp_dir().join(format!("restact-bare-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    Command::new(env!("CARGO_BIN_EXE_restact"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &work)
        .env("RESTACT_CONFIG", work.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap()
}

async fn stderr(status: u16, args: Vec<&'static str>) -> String {
    let h = host(status).await;
    let url = h.url.clone();
    let out = tokio::task::spawn_blocking(move || run(url, args)).await.unwrap();
    assert!(!out.status.success());
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn names_both(s: &str) {
    assert!(s.contains("server or a proxy in front of it"), "{s}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_414_on_a_request_names_the_server_or_a_proxy() {
    let s = stderr(414, vec!["get", "demo/thing"]).await;
    names_both(&s);
    assert!(s.contains("restactd: 64 KiB") && s.contains("request body"), "{s}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_431_names_the_server_or_a_proxy() {
    let s = stderr(431, vec!["get", "demo/thing"]).await;
    names_both(&s);
    assert!(s.contains("128 KiB") && s.contains("100 header fields"), "{s}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_414_on_a_deploy_names_the_query_string() {
    let dir = std::env::temp_dir().join(format!("restact-bare-src-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("v.js");
    std::fs::write(&src, "function invoke() {}").unwrap();
    let path: &'static str = Box::leak(src.to_str().unwrap().to_string().into_boxed_str());
    let s = stderr(414, vec!["deploy", "--verb", "e2e:v", path]).await;
    names_both(&s);
    assert!(s.contains("query string") && s.contains("calls"), "{s}");
    assert!(!s.contains("request body"), "{s}");
}
