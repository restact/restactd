//! ADR-0133: an `http` target's client trusts no certificates, so a host that answers 301 to its
//! https address is a configuration error the bridge must name, not a bare "error sending request".
//! Black-box: the real binary on stdio against a stub that redirects everything to an https URL.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::kill_on_drop::SpawnOwned as _;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

#[test]
fn an_http_target_that_redirects_to_https_names_the_redirect_and_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut stream = stream;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
            }
            let _ = write!(
                stream,
                "HTTP/1.1 301 Moved Permanently\r\nlocation: https://host.example/.well-known/restact\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_restact"))
        .arg("mcp")
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_MCP_HOST_URL", format!("http://127.0.0.1:{port}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_owned()
        .expect("spawn restact mcp");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let req = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {}}}});
    writeln!(stdin, "{req}").unwrap();
    stdin.flush().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if line.contains("\"id\":1") {
                let _ = tx.send(line);
                break;
            }
        }
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(30));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let reply = got.expect("no tools/list answer within 30s");
    assert!(reply.contains("discovery failed"), "{reply}");
    assert!(reply.contains("redirects to https://host.example"), "{reply}");
    assert!(reply.contains("an http target trusts no certificates"), "{reply}");
    assert!(!reply.contains("ADR-"), "{reply}");
}
