//! Two server processes on one PostgreSQL database and one secrets file (ADR-0087): writes of one secret that meet on
//! different nodes wait for each other, so the record always names a version the backend holds and nothing else is kept.
//!
//! The database comes from `RESTACT_DATABASE_URL`, as in `seed_dirs_pg`. Run:
//! `cargo test -p restactd --features postgres --test admin_durable -- secrets_two_nodes_pg::`.
#![cfg(feature = "postgres")]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use super::seed_dirs_pg::{database, mint, suffix, Node};
use crate::private_tempdir;

struct Pair {
    nodes: [Node; 2],
    file: PathBuf,
    token: String,
    _dir: tempfile::TempDir,
}

fn pair(url: &str) -> Pair {
    let dir = private_tempdir::private_tempdir();
    let file = dir.path().join("secrets.json");
    let secrets = format!("file:{}", file.display());
    let env = [("RESTACT_SECRETS_URL", secrets.as_str())];
    let mut nodes = [Node::spawn_with(url, None, &env), Node::spawn_with(url, None, &env)];
    nodes.iter_mut().for_each(Node::wait_up);
    Pair { nodes, file, token: mint("alice"), _dir: dir }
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

    /// Both requests at the same moment, each on its own node. The test holds the lock every write of the file takes until
    /// both are under way, so they meet inside one write however fast the backend is: without the secret's own lock both
    /// would have read the same record by then.
    fn at_once(&self, a: impl Fn() -> u16 + Sync, b: impl Fn() -> u16 + Sync) -> (u16, u16) {
        let mut lock = self.file.clone().into_os_string();
        lock.push(".lock");
        let held = std::fs::OpenOptions::new().write(true).open(lock).expect("the file's lock");
        held.lock().expect("lock");
        std::thread::scope(|s| {
            let (first, second) = (s.spawn(&a), s.spawn(&b));
            std::thread::sleep(MEET);
            drop(held);
            (first.join().expect("joined"), second.join().expect("joined"))
        })
    }

    /// The secrets file holds the version the record names and no other; both nodes say so. Returns whether the secret exists.
    fn agree(&self, name: &str, what: &str) -> bool {
        let (code, seen) = self.send(0, "GET", name, "", None);
        assert_eq!(
            (code, &seen),
            (self.send(1, "GET", name, "", None).0, &self.send(1, "GET", name, "", None).1),
            "{what}"
        );
        let named: Vec<String> = seen["body"]["version"]
            .as_str()
            .map(|v| format!("{name}:{v}"))
            .filter(|_| code == 200)
            .into_iter()
            .collect();
        let file = std::fs::read(&self.file).expect("the secrets file");
        let held: BTreeMap<String, Value> = serde_json::from_slice(&file).expect("a JSON object");
        let held: Vec<String> = held.into_keys().filter(|k| k.starts_with(&format!("{name}:"))).collect();
        assert_eq!(held, named, "{what}: the backend and the record differ ({code})");
        code == 200
    }
}

const ROUNDS: usize = 25;
/// Long enough for both requests to reach the secrets file.
const MEET: Duration = Duration::from_millis(200);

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
