//! `deploy --update` answers `201` when it defined the caller's own verb over an inherited one, and
//! the client has to say so rather than report an edit.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use restact::testing::{json_reply, mock_router, MockHost};
use serde_json::Value;
use std::process::Command;

async fn host(put_status: u16) -> MockHost {
    let discovery: Value = serde_json::from_str(include_str!("../fixtures/discovery-real.json")).unwrap();
    mock_router(move |req| {
        if req.path.starts_with("/.well-known/restact") {
            json_reply(200, &discovery)
        } else {
            (put_status, String::new(), Vec::new())
        }
    })
    .await
}

/// Runs `restact [--json] deploy v.js --verb e2e:v --update` and returns its stdout.
fn update(tag: &str, url: &str, json: bool) -> String {
    let dir = std::env::temp_dir().join(format!("restact-update-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("v.js");
    std::fs::write(&src, "function invoke(i) { return {}; }").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restact"));
    if json {
        cmd.arg("--json");
    }
    let out = cmd
        .args(["deploy", "--verb", "e2e:v", "--update"])
        .arg(&src)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &dir)
        .env("RESTACT_CONFIG", dir.join("none.toml"))
        .env("RESTACT_URL", url)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_201_to_update_is_reported_as_a_new_definition_over_the_inherited_verb() {
    let h = host(201).await;
    assert_eq!(update("c", &h.url, false), "created e2e:v (your own definition, over the inherited verb)\n");
    let doc: Value = serde_json::from_str(&update("cj", &h.url, true)).unwrap();
    assert_eq!((doc["action"].as_str(), doc["status"].as_u64()), (Some("created"), Some(201)), "{doc}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_204_to_update_is_still_reported_as_an_update() {
    let h = host(204).await;
    assert_eq!(update("u", &h.url, false), "updated e2e:v\n");
    let doc: Value = serde_json::from_str(&update("uj", &h.url, true)).unwrap();
    assert_eq!((doc["action"].as_str(), doc["status"].as_u64()), (Some("updated"), Some(204)), "{doc}");
}
