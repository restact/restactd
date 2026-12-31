//! `--run-accessor` / `--skip-accessor` on `put` and `rm`: an operator's choice where their object write would reach an
//! accessor, sent as X-Restact-Operator-Exempt on object paths only.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, CapturedRequest, MockHost};
use serde_json::json;
use std::process::{Command, Stdio};

const FIELD: &str = "x-restact-operator-exempt";

struct Run {
    code: Option<i32>,
    stderr: String,
}

async fn host() -> MockHost {
    mock_router(|_| json_reply(200, &json!({"ok": true}))).await
}

async fn restact(url: &str, args: &[&str]) -> Run {
    let url = url.to_string();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let work = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("restact-operator-accessor");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("doc.json"), b"{\"a\":1}").unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_restact"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &work)
            .env("RESTACT_CONFIG", work.join("config.toml"))
            .env("RESTACT_TOKEN", "operator-token")
            .current_dir(&work)
            .arg(&args[0])
            .args(["--url", &url])
            .args(args[1..].iter())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        Run { code: out.status.code(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() }
    })
    .await
    .unwrap()
}

fn data_requests(h: &MockHost) -> Vec<CapturedRequest> {
    h.requests().into_iter().filter(|r| !r.path.starts_with("/.well-known/restact")).collect()
}

#[tokio::test]
async fn put_and_rm_send_the_choice_and_nothing_unasked() {
    let h = host().await;
    let cases: &[(&[&str], &str, Option<&str>)] = &[
        (&["put", "--run-accessor", "ws/1/doc", "doc.json"], "PUT", Some("run-accessor")),
        (&["put", "--skip-accessor", "ws/1/doc", "doc.json"], "PUT", Some("skip-accessor")),
        (&["rm", "--yes", "--run-accessor", "ws/1/doc"], "DELETE", Some("run-accessor")),
        (&["rm", "--yes", "--skip-accessor", "ws/1/doc"], "DELETE", Some("skip-accessor")),
        (&["put", "ws/1/doc", "doc.json"], "PUT", None),
        (&["rm", "--yes", "ws/1/doc"], "DELETE", None),
    ];
    for (args, method, value) in cases {
        let before = data_requests(&h).len();
        let run = restact(&h.url, args).await;
        assert_eq!(run.code, Some(0), "{args:?}: {}", run.stderr);
        let reqs = data_requests(&h);
        assert_eq!(reqs.len(), before + 1, "{args:?}");
        let req = reqs.last().unwrap();
        assert_eq!((req.method.as_str(), req.header(FIELD)), (*method, *value), "{args:?}");
    }
}

#[tokio::test]
async fn the_choice_is_one_of_two_and_for_object_paths_only() {
    let h = host().await;
    let cases: &[&[&str]] = &[
        &["put", "--run-accessor", "--skip-accessor", "ws/1/doc", "doc.json"],
        &["rm", "--yes", "--skip-accessor", "--run-accessor", "ws/1/doc"],
        &["put", "--run-accessor", "demo:store", "doc.json"],
        &["put", "--skip-accessor", "demo:store/policy", "doc.json"],
        &["rm", "--yes", "--skip-accessor", "demo:store"],
        &["rm", "--yes", "--run-accessor", "demo:store"],
    ];
    for args in cases {
        let run = restact(&h.url, args).await;
        assert_eq!(run.code, Some(2), "{args:?}: {}", run.stderr);
        assert!(!run.stderr.contains("unexpected argument"), "{args:?}: {}", run.stderr);
    }
    assert!(data_requests(&h).is_empty(), "nothing refused here reached the server");
}
