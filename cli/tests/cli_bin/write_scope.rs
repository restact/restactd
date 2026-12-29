//! Invocation write scope in the client (ADR-0187, feature invocation-write-scope): `--write-scope` / `--write-scope-none`
//! on `call`, `put` and `rm` send the Restact-Write-Scope request header as an RFC 9651 List of Strings or the
//! Token `none`; members are validated locally with the host's rules; a host that does not advertise the
//! token is refused locally; a scoped response without the echo draws a warning.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::testing::{json_reply, mock_router, problem_reply, MockHost, Reply};
use serde_json::json;
use std::process::{Command, Stdio};

const TOKEN: &str = "invocation-write-scope";
const FIELD: &str = "restact-write-scope";

fn discovery(features: &[&str]) -> serde_json::Value {
    json!({"service": {"version": "0.9.0", "features": features}, "verbs": [
        {"route": "demo:shout", "verb": {"kind": "function", "name": "shout", "binding": "none", "sourceMediaType": "application/wasm"}},
        {"route": "demo:store", "verb": {"kind": "action", "name": "store", "binding": "none", "sourceMediaType": "application/wasm"}}
    ]})
}

async fn host(
    features: &'static [&'static str],
    data: impl Fn(&restact::testing::CapturedRequest) -> Reply + Send + 'static,
) -> MockHost {
    let doc = discovery(features);
    mock_router(move |req| if req.path.starts_with("/.well-known/restact") { json_reply(200, &doc) } else { data(req) })
        .await
}

async fn echoing_host() -> MockHost {
    host(&[TOKEN], |req| match req.header(FIELD) {
        Some(v) => (
            200,
            format!("content-type: application/json\r\n{FIELD}: {v}\r\n"),
            json!({"ok": true}).to_string().into_bytes(),
        ),
        None => json_reply(200, &json!({"ok": true})),
    })
    .await
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn restact(url: &str, args: &[&str]) -> Run {
    let url = url.to_string();
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let work = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("restact-1847");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("doc.json"), b"{\"a\":1}").unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_restact"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &work)
            .env("RESTACT_CONFIG", work.join("config.toml"))
            .env("RESTACT_TOKEN", "alice-token")
            .current_dir(&work)
            .arg(&args[0])
            .args(["--url", &url])
            .args(args[1..].iter())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        Run {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    })
    .await
    .unwrap()
}

fn data_requests(h: &MockHost) -> Vec<restact::testing::CapturedRequest> {
    h.requests().into_iter().filter(|r| !r.path.starts_with("/.well-known/restact")).collect()
}

fn unknown_option(run: &Run) -> bool {
    run.stderr.contains("unexpected argument")
}

#[tokio::test]
async fn write_scope_call_put_rm_and_unscoped_headers() {
    let h = echoing_host().await;
    let cases: &[(&str, &[&str], &str, Option<&str>)] = &[
        (
            "fn two scopes",
            &["call", "--write-scope", "ws/1", "--write-scope", "ws/2/a", "demo:shout"],
            "GET",
            Some("\"ws/1\", \"ws/2/a\""),
        ),
        ("action scope", &["call", "--write-scope", "ws/1", "demo:store"], "POST", Some("\"ws/1\"")),
        ("action none", &["call", "--write-scope-none", "demo:store"], "POST", Some("none")),
        ("put scope", &["put", "--write-scope", "ws/1", "ws/1/doc", "doc.json"], "PUT", Some("\"ws/1\"")),
        ("rm none", &["rm", "--yes", "--write-scope-none", "ws/1/doc"], "DELETE", Some("none")),
        ("call unscoped", &["call", "demo:store"], "POST", None),
        ("put unscoped", &["put", "ws/1/doc", "doc.json"], "PUT", None),
        ("rm unscoped", &["rm", "--yes", "ws/1/doc"], "DELETE", None),
    ];
    for (label, args, want_method, want_hdr) in cases {
        let before = data_requests(&h).len();
        let run = restact(&h.url, args).await;
        assert_eq!(run.code, Some(0), "{label}: {}", run.stderr);
        let reqs = data_requests(&h);
        assert_eq!(reqs.len(), before + 1, "{label}");
        let req = reqs.last().unwrap();
        assert_eq!((req.method.as_str(), req.header(FIELD)), (*want_method, *want_hdr), "{label}");
    }
}

#[tokio::test]
async fn write_scope_member_encoding_cap_and_length_bounds() {
    let h = echoing_host().await;
    // Percent-encoding of members.
    for (member, wire) in [
        ("my docs/a", "\"my%20docs/a\""),
        ("caf\u{e9}/1", "\"caf%C3%A9/1\""),
        ("ws/a\"q", "\"ws/a%22q\""),
        ("a,b/1", "\"a%2Cb/1\""),
    ] {
        let run = restact(&h.url, &["call", "--write-scope", member, "demo:store"]).await;
        assert_eq!(run.code, Some(0), "{member:?}: {}", run.stderr);
        let hdr = data_requests(&h).pop().unwrap().header(FIELD).unwrap().to_string();
        assert!(hdr == wire && hdr.is_ascii(), "{member:?}: {hdr}");
    }

    // 16 members accepted; 17 refused before any request.
    let members: Vec<String> = (0..16).map(|i| format!("ws/{i}")).collect();
    let mut args16 = vec!["call"];
    for m in &members {
        args16.push("--write-scope");
        args16.push(m);
    }
    args16.push("demo:store");
    let run16 = restact(&h.url, &args16).await;
    assert_eq!(run16.code, Some(0), "{}", run16.stderr);
    assert_eq!(data_requests(&h).pop().unwrap().header(FIELD).unwrap().matches('"').count(), 32);

    let before = data_requests(&h).len();
    let seventeenth = "ws/16".to_string();
    let mut args17 = vec!["call"];
    for m in members.iter().chain(std::iter::once(&seventeenth)) {
        args17.push("--write-scope");
        args17.push(m);
    }
    args17.push("demo:store");
    let run17 = restact(&h.url, &args17).await;
    assert!(
        run17.code == Some(2)
            && !unknown_option(&run17)
            && run17.stderr.contains("16")
            && data_requests(&h).len() == before,
        "{}",
        run17.stderr
    );

    // 1024 bytes accepted; 1025 bytes refused.
    let ok = format!("{}/{}", "a".repeat(511), "b".repeat(512));
    assert_eq!(ok.len(), 1024);
    let run_ok = restact(&h.url, &["call", "--write-scope", &ok, "demo:store"]).await;
    assert_eq!(run_ok.code, Some(0), "{}", run_ok.stderr);
    assert_eq!(data_requests(&h).pop().unwrap().header(FIELD), Some(format!("\"{ok}\"").as_str()));

    let before = data_requests(&h).len();
    let over = format!("{ok}c");
    let run_over = restact(&h.url, &["call", "--write-scope", &over, "demo:store"]).await;
    assert!(
        run_over.code == Some(2) && run_over.stderr.contains("1024") && data_requests(&h).len() == before,
        "{}",
        run_over.stderr
    );
}

#[tokio::test]
async fn write_scope_local_validation_conflicts_and_header_refusal() {
    let h = echoing_host().await;
    // Control: valid call reaches host.
    assert_eq!(restact(&h.url, &["call", "--write-scope", "ws/1", "demo:store"]).await.code, Some(0));
    let before = data_requests(&h).len();

    // --write-scope and --write-scope-none are exclusive.
    let run = restact(&h.url, &["call", "--write-scope", "ws/1", "--write-scope-none", "demo:store"]).await;
    assert!(run.code == Some(2) && !unknown_option(&run), "{}", run.stderr);

    // Trailing slash suggests plain form; all invalid members refused locally.
    let ts = restact(&h.url, &["call", "--write-scope", "ws/1/", "demo:store"]).await;
    assert!(ts.code == Some(2) && ts.stderr.contains("\"ws/1\""), "{}", ts.stderr);

    for member in [
        "",
        "/ws/1",
        "ws//a",
        "ws/./a",
        "ws/../a",
        "ws/{id}",
        "ws/*",
        "demo:store",
        "ws/a:b",
        "ws\\a",
        "ws/a\tb",
        "ws/%41",
        "ws/%2e%2e",
        "ws/1/",
        "ws/1//",
        "ws/@a",
        "ws/@",
        " ws/1",
        "ws/1 ",
    ] {
        let run = restact(&h.url, &["call", "--write-scope", member, "demo:store"]).await;
        assert!(run.code == Some(2) && !unknown_option(&run), "{member:?}: {}", run.stderr);
    }

    // Verb routes on put/rm refuse scope.
    for args in [
        &["put", "--write-scope", "ws/1", "demo:store", "doc.json"][..],
        &["put", "--write-scope-none", "demo:store/policy", "doc.json"][..],
        &["rm", "--yes", "--write-scope", "ws/1", "demo:store"][..],
        &["rm", "--yes", "--write-scope-none", "demo:store"][..],
    ] {
        let run = restact(&h.url, args).await;
        assert!(run.code == Some(2) && !unknown_option(&run), "{args:?}: {}", run.stderr);
    }

    // --header cannot set Restact-Write-Scope.
    for kv in ["Restact-Write-Scope=x", "restact-write-scope=none"] {
        let run = restact(&h.url, &["call", "--header", kv, "demo:store"]).await;
        assert!(run.code == Some(2) && run.stderr.contains("--write-scope"), "{kv}: {}", run.stderr);
    }

    assert_eq!(data_requests(&h).len(), before, "none of the refused calls reached the host");
}

#[tokio::test]
async fn write_scope_feature_gating_and_host_403() {
    let no_tok = host(&[], |_| json_reply(200, &json!({"ok": true}))).await;
    for args in [
        &["call", "--write-scope", "ws/1", "demo:store"][..],
        &["call", "--write-scope-none", "demo:store"][..],
        &["put", "--write-scope", "ws/1", "ws/1/doc", "doc.json"][..],
        &["rm", "--yes", "--write-scope", "ws/1", "ws/1/doc"][..],
    ] {
        let run = restact(&no_tok.url, args).await;
        assert!(run.code == Some(3) && !unknown_option(&run) && run.stderr.contains(TOKEN), "{args:?}: {}", run.stderr);
    }
    assert!(data_requests(&no_tok).is_empty());

    let h403 = host(&[TOKEN], |_| problem_reply(403, "outside the write scope")).await;
    let run = restact(&h403.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    assert_eq!(
        (run.code, data_requests(&h403).len(), data_requests(&h403)[0].header(FIELD)),
        (Some(4), 1, Some("\"ws/1\""))
    );
    assert!(run.stderr.contains("outside the write scope"), "{}", run.stderr);
}

#[tokio::test]
async fn write_scope_echo_warnings_and_single_discovery() {
    // Echoed response draws no warning and reads discovery exactly once.
    let h_echo = echoing_host().await;
    let r = restact(&h_echo.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    assert_eq!(r.code, Some(0));
    assert!(!r.stderr.to_ascii_lowercase().contains(FIELD), "{}", r.stderr);
    assert_eq!(h_echo.requests().iter().filter(|req| req.path.starts_with("/.well-known/restact")).count(), 1);

    // Missing echo warns on scoped call, never on unscoped call.
    let h_silent = host(&[TOKEN], |_| json_reply(200, &json!({"ok": true}))).await;
    let r_scoped = restact(&h_silent.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    let low = r_scoped.stderr.to_ascii_lowercase();
    assert!(
        r_scoped.code == Some(0)
            && low.contains("warning")
            && low.contains(FIELD)
            && r_scoped.stdout.contains("\"ok\""),
        "{}",
        r_scoped.stderr
    );

    let r_unscoped = restact(&h_silent.url, &["call", "demo:store"]).await;
    assert!(r_unscoped.code == Some(0) && !r_unscoped.stderr.to_ascii_lowercase().contains(FIELD));

    // Different echo warns naming applied scope.
    let h_diff = host(&[TOKEN], |_| {
        (
            200,
            format!("content-type: application/json\r\n{FIELD}: \"other/1\"\r\n"),
            json!({"ok": true}).to_string().into_bytes(),
        )
    })
    .await;
    let r_diff = restact(&h_diff.url, &["call", "--write-scope", "ws/1", "demo:store"]).await;
    assert!(
        r_diff.code == Some(0) && r_diff.stderr.contains("warning") && r_diff.stderr.contains("other/1"),
        "{}",
        r_diff.stderr
    );
}

#[tokio::test]
async fn json_output_carries_the_applied_scope_and_the_echo_warning() {
    let commands: [&[&str]; 3] =
        [&["call", "demo:store"], &["put", "ws/1/doc", "doc.json"], &["rm", "ws/1/doc", "--yes"]];
    let json_run = |url: String, command: &'static [&'static str], scoped: bool| async move {
        let mut args = command.to_vec();
        args.push("--json");
        if scoped {
            args.extend(["--write-scope", "ws/1"]);
        }
        let run = restact(&url, &args).await;
        assert_eq!(run.code, Some(0), "{args:?}: {}", run.stderr);
        (serde_json::from_str::<serde_json::Value>(&run.stdout).unwrap(), run.stderr)
    };
    let h_echo = echoing_host().await;
    let h_silent = host(&[TOKEN], |_| json_reply(200, &json!({"ok": true}))).await;
    let h_diff = host(&[TOKEN], |_| {
        (200, format!("content-type: application/json\r\n{FIELD}: \"other/1\"\r\n"), b"{\"ok\":true}".to_vec())
    })
    .await;
    for command in commands {
        let (doc, _) = json_run(h_echo.url.clone(), command, true).await;
        assert_eq!(doc["writeScope"], "\"ws/1\"", "{command:?}: {doc}");
        assert!(doc.get("warnings").is_none(), "{command:?}: {doc}");

        let (doc, _) = json_run(h_echo.url.clone(), command, false).await;
        assert_eq!(doc.get("writeScope"), Some(&json!(null)), "{command:?}: {doc}");
        assert!(doc.get("warnings").is_none(), "{command:?}: {doc}");

        for (h, applied) in [(&h_silent, json!(null)), (&h_diff, json!("\"other/1\""))] {
            let (doc, stderr) = json_run(h.url.clone(), command, true).await;
            assert_eq!(doc["writeScope"], applied, "{command:?}: {doc}");
            assert_eq!(
                doc["warnings"],
                json!([{"code": "write-scope-unconfirmed", "sent": "\"ws/1\"", "applied": applied}]),
                "{command:?}: {doc}"
            );
            assert!(stderr.contains("warning:"), "{command:?}: {stderr}");
        }
    }

    // With -o the body goes to the file and the document still says which scope applied.
    let out = restact(&h_silent.url, &["call", "demo:store", "--json", "--write-scope", "ws/1", "-o", "out.bin"]).await;
    let doc: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!((&doc["writeScope"], &doc["warnings"][0]["code"]), (&json!(null), &json!("write-scope-unconfirmed")));

    // An echo that differs only in spacing confirms the scope.
    let h_spaced = host(&[TOKEN], |_| (200, format!("{FIELD}: \"a\",\"b\"\r\n"), b"{}".to_vec())).await;
    let args = ["call", "demo:store", "--json", "--write-scope", "a", "--write-scope", "b"];
    let run = restact(&h_spaced.url, &args).await;
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    assert!(doc.get("warnings").is_none() && !run.stderr.contains("warning:"), "{doc} {}", run.stderr);

    // The server's own warnings stay beside this one, and an empty body changes nothing.
    let h_warns = host(&[TOKEN], |_| {
        (204, "restact-warning: accessor-read-boundary;verb=get;target=instance\r\n".to_string(), Vec::new())
    })
    .await;
    let run = restact(&h_warns.url, &["put", "ws/1/doc", "doc.json", "--json", "--write-scope", "ws/1"]).await;
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    let warnings = doc["warnings"].as_array().unwrap();
    assert_eq!((warnings.len(), &warnings[1]["code"]), (2, &json!("write-scope-unconfirmed")), "{doc}");

    // An object read has no scope, so it gains no member.
    let got = restact(&h_echo.url, &["get", "ws/1/doc", "--json"]).await;
    assert!(serde_json::from_str::<serde_json::Value>(&got.stdout).unwrap().get("writeScope").is_none());
}
