//! Two server processes on one PostgreSQL database and one OpenBao (ADR-0087): writes of one secret that meet on
//! different nodes wait for each other, so the record always names a version the backend holds and nothing else is kept.
//!
//! The OpenBao is a stub on loopback that stores what it is given. The database comes from
//! `RESTACT_DATABASE_URL`, as in `seed_dirs_pg`. Run:
//! `cargo test -p restactd --features postgres,openbao --test admin_durable -- secrets_two_nodes_pg::`.
#![cfg(all(feature = "postgres", feature = "openbao"))]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::seed_dirs_pg::{database, mint, suffix, Node};
use crate::private_tempdir;

/// Every value the stub holds, by `<name>/<version>`.
type Held = Arc<Mutex<BTreeMap<String, String>>>;

fn openbao() -> (u16, Held) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let held = Held::default();
    let all = held.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let all = all.clone();
            std::thread::spawn(move || answer(conn, &all));
        }
    });
    (port, held)
}

fn answer(mut conn: TcpStream, held: &Held) {
    let mut lines = BufReader::new(conn.try_clone().expect("clone"));
    let (mut first, mut length) = (String::new(), 0);
    if lines.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    loop {
        let mut line = String::new();
        if lines.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = n.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    if lines.read_exact(&mut body).is_err() {
        return;
    }
    // Long enough for the other node's request to arrive while this one is under way.
    std::thread::sleep(Duration::from_millis(5));
    let mut words = first.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let (code, out) = if let Some(key) = path.strip_prefix("/v1/secret/data/") {
        let mut held = held.lock().unwrap();
        if method == "GET" {
            match held.get(key) {
                Some(v) => (200, json!({"data": {"data": {"value_b64": v}}}).to_string()),
                None => (404, "{}".to_string()),
            }
        } else {
            let sent: Value = serde_json::from_slice(&body).expect("a JSON body");
            held.insert(key.to_string(), sent["data"]["value_b64"].as_str().expect("a value").to_string());
            (200, "{}".to_string())
        }
    } else if let Some(key) = path.strip_prefix("/v1/secret/metadata/") {
        held.lock().unwrap().remove(key);
        (204, String::new())
    } else {
        (200, r#"{"data":{"id":"stub"}}"#.to_string())
    };
    let head = format!("HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", out.len());
    let _ = conn.write_all((head + &out).as_bytes());
}

struct Pair {
    nodes: [Node; 2],
    held: Held,
    token: String,
    _dir: tempfile::TempDir,
}

fn pair(url: &str) -> Pair {
    let (port, held) = openbao();
    let dir = private_tempdir::private_tempdir();
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "s.stub").expect("write");
    std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    let secrets = format!("http://127.0.0.1:{port}/secret");
    let env = [
        ("RESTACT_SECRETS_URL", secrets.as_str()),
        ("RESTACT_SECRETS_TOKEN_FILE", token_file.to_str().expect("utf-8")),
    ];
    let mut nodes = [Node::spawn_with(url, None, &env), Node::spawn_with(url, None, &env)];
    nodes.iter_mut().for_each(Node::wait_up);
    Pair { nodes, held, token: mint("alice"), _dir: dir }
}

impl Pair {
    fn send(&self, node: usize, method: &str, name: &str, body: &str, if_match: Option<&str>) -> (u16, Value) {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            .build()
            .into();
        let mut req = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{}/secrets/{name}", self.nodes[node].base.as_ref().expect("up")))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(tag) = if_match {
            req = req.header("If-Match", tag);
        }
        let res = agent.run(req.body(body).expect("request")).expect("an answer");
        let tag = res.headers().get("etag").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let code = res.status().as_u16();
        let text = res.into_body().read_to_string().unwrap_or_default();
        (code, json!({"etag": tag, "body": serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))}))
    }

    /// Both requests at the same moment, each on its own node.
    fn at_once(&self, a: impl Fn() -> u16 + Sync, b: impl Fn() -> u16 + Sync) -> (u16, u16) {
        let gate = Barrier::new(2);
        std::thread::scope(|s| {
            let first = s.spawn(|| {
                gate.wait();
                a()
            });
            gate.wait();
            let second = b();
            (first.join().expect("joined"), second)
        })
    }

    /// The stub holds the version the record names and no other; both nodes say so. Returns whether the secret exists.
    fn agree(&self, name: &str, what: &str) -> bool {
        let (code, seen) = self.send(0, "GET", name, "", None);
        assert_eq!(
            (code, &seen),
            (self.send(1, "GET", name, "", None).0, &self.send(1, "GET", name, "", None).1),
            "{what}"
        );
        let named: Vec<String> = seen["body"]["version"]
            .as_str()
            .map(|v| format!("{name}/{v}"))
            .filter(|_| code == 200)
            .into_iter()
            .collect();
        let held: Vec<String> =
            self.held.lock().unwrap().keys().filter(|k| k.starts_with(&format!("{name}/"))).cloned().collect();
        assert_eq!(held, named, "{what}: the backend and the record differ ({code})");
        code == 200
    }
}

const ROUNDS: usize = 25;

#[test]
fn a_put_and_a_delete_on_two_nodes_leave_the_record_and_the_backend_in_agreement() {
    let Some(url) = database() else { return };
    let p = pair(&url);
    let mut left = [0; 2];
    for round in 0..ROUNDS {
        let name = format!("sec2n{}/r{round}", suffix());
        assert_eq!(p.send(0, "PUT", &name, r#"{"value":"one"}"#, None).0, 201);
        let (put, gone) = p.at_once(
            || p.send(round % 2, "PUT", &name, r#"{"value":"two"}"#, None).0,
            || p.send(1 - round % 2, "DELETE", &name, "", None).0,
        );
        assert_eq!(gone, 204, "round {round}");
        // The one that came second decides: a PUT after the DELETE creates the secret anew.
        let stands = p.agree(&name, &format!("round {round}: PUT {put}"));
        assert_eq!(put, if stands { 201 } else { 200 }, "round {round}");
        left[usize::from(stands)] += 1;
    }
    eprintln!("DELETE last: {}, PUT last: {}", left[0], left[1]);
}

#[test]
fn with_if_match_only_one_of_a_put_and_a_delete_on_two_nodes_succeeds() {
    let Some(url) = database() else { return };
    let p = pair(&url);
    for round in 0..ROUNDS {
        let name = format!("sec2m{}/r{round}", suffix());
        let (code, made) = p.send(0, "PUT", &name, r#"{"value":"one"}"#, None);
        assert_eq!(code, 201);
        let tag = made["etag"].as_str().expect("an ETag").to_string();
        let got = p.at_once(
            || p.send(round % 2, "PUT", &name, r#"{"value":"two"}"#, Some(&tag)).0,
            || p.send(1 - round % 2, "DELETE", &name, "", Some(&tag)).0,
        );
        let stands = p.agree(&name, &format!("round {round}: {got:?}"));
        assert_eq!(got, if stands { (200, 412) } else { (412, 204) }, "round {round}");
    }
}

#[test]
fn two_rotations_on_two_nodes_leave_one_value() {
    let Some(url) = database() else { return };
    let p = pair(&url);
    for round in 0..ROUNDS {
        let name = format!("sec2r{}/r{round}", suffix());
        assert_eq!(p.send(0, "PUT", &name, r#"{"value":"one"}"#, None).0, 201);
        let got = p.at_once(
            || p.send(0, "PUT", &name, r#"{"value":"two"}"#, None).0,
            || p.send(1, "PUT", &name, r#"{"value":"three"}"#, None).0,
        );
        assert_eq!(got, (200, 200), "round {round}");
        assert!(p.agree(&name, &format!("round {round}")), "round {round}");
    }
}
