//! A stand-in for an isolation parent, for tests that drive a `RESTACT_WORKER=1` child directly (ADR-0180).
//!
//! A worker holds no compile-cache key and never compiles: it asks its parent for each component over the framed
//! stdio channel and opens the answer under a per-boot key it was handed in the request. A test that hand-builds
//! the request therefore has to play that parent. It hands the worker a key and an answer cap, then answers each
//! `artifact` query with the real compile child (this binary, re-executed under `RESTACT_COMPILE_CHILD`) sealing
//! the component directly under that key, so the worker opens the same bytes it would from a real parent.
//!
//! Every frame on the worker's stdout is read here, so the helper also fails on anything that is not a `query`
//! or the one `reply` frame (worker stdout is sacred).
#![allow(dead_code)]

use crate::kill_on_drop::SpawnOwned;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use sha2::{Digest, Sha256};

/// Types of the frames on the worker pipe.
const REQUEST: u8 = 0;
const QUERY: u8 = 1;
const ANSWER: u8 = 2;
const REPLY: u8 = 3;

/// The largest answer the worker is told to accept: a sealed entry at the cache's 64 MiB cap, its overhead and the
/// JSON head.
const ANSWER_CAP: usize = (64 << 20) + 16 * 1024;

/// How long one driven worker may run before it is killed. A compile child is not killed by this: it has its own
/// wall limit.
const RUN_DEADLINE: Duration = Duration::from_secs(120);

pub struct Driven {
    pub status: ExitStatus,
    /// The worker's one `reply` frame exactly as it wrote it (u32 big-endian length, type byte 3, the JSON).
    pub reply_frame: Vec<u8>,
    /// How many `artifact` queries the worker made.
    pub queries: usize,
    pub stderr: String,
}

fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = (payload.len() as u32 + 1).to_be_bytes().to_vec();
    f.push(ty);
    f.extend_from_slice(payload);
    f
}

/// A query's JSON may not exceed this (the host's own cap on a worker's query).
const QUERY_CAP: usize = 4 * 1024;
/// The most a reply may claim, so a corrupt length cannot make the test allocate it.
const REPLY_CAP: usize = 128 << 20;

/// One frame from the worker, or `None` at a clean end of stdout. The 5-byte head is checked before any payload
/// is allocated: only a query or the reply may appear on a worker's stdout, and a length past that type's cap is a
/// stdout leak.
fn read_frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head).ok()?;
    let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let ty = head[4];
    assert!(len >= 1, "worker stdout leak: a zero-length frame");
    let cap = match ty {
        QUERY => QUERY_CAP,
        REPLY => REPLY_CAP,
        other => panic!("worker stdout leak: a frame of type {other} that is neither a query nor the reply"),
    };
    assert!(len - 1 <= cap, "worker stdout leak: a type {ty} frame claims {} bytes, over its {cap}-byte cap", len - 1);
    let mut payload = vec![0u8; len - 1];
    r.read_exact(&mut payload).expect("worker stdout: a frame cut short");
    Some((ty, payload))
}

/// A sealed entry for `module` under `key`, made by the real compile child.
fn compile_sealed(module: &[u8], key: &[u8; 32]) -> Vec<u8> {
    let mut req = b"RACC2\n".to_vec();
    req.push(0); // compile
    req.extend_from_slice(&(4096u64 << 20).to_le_bytes()); // memory
    req.extend_from_slice(&120u32.to_le_bytes()); // cpu seconds
    req.extend_from_slice(&250_000u32.to_le_bytes()); // wall ms
    req.extend_from_slice(&0u32.to_le_bytes()); // no count limit
    req.push(0); // not parallel
    req.extend_from_slice(&(64u64 << 20).to_le_bytes()); // artifact cap
    req.extend_from_slice(key);
    req.extend_from_slice(&std::process::id().to_le_bytes()); // the child checks its parent is this process
    req.push(0); // no confinement domain
    req.extend_from_slice(&(module.len() as u32).to_le_bytes());
    req.extend_from_slice(module);
    let mut child = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .env_clear()
        .env("RESTACT_COMPILE_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn_owned()
        .expect("spawn the compile child");
    let mut stdin = child.stdin.take().expect("child stdin");
    let writer = std::thread::spawn(move || stdin.write_all(&req));
    let mut out = Vec::new();
    child.stdout.take().expect("child stdout").read_to_end(&mut out).expect("read the compile child");
    let _ = writer.join();
    let status = child.wait().expect("reap the compile child");
    assert!(
        out.len() >= 7 && &out[..6] == b"RACR1\n",
        "compile child ({status}): no response frame ({} bytes)",
        out.len()
    );
    assert_eq!(out[6], 1, "compile child ({status}) refused the component: {:?}", String::from_utf8_lossy(&out[7..]));
    assert!(out.len() >= 15, "compile child ({status}): an ok frame cut short ({} bytes)", out.len());
    let len = u64::from_le_bytes(out[7..15].try_into().expect("8 bytes")) as usize;
    assert_eq!(out.len(), 15 + len, "compile child ({status}): a short entry");
    out.split_off(15)
}

/// Runs `cmd` (a worker: env already set, stdio not) as the parent of `wire`: the request is `wire` plus the
/// artifact channel, and `components` (path of a wasm file each) are the only components the parent can serve.
/// Waits for the worker's reply and exit.
pub fn drive(mut cmd: Command, mut wire: serde_json::Value, components: &[&Path]) -> Driven {
    let mut served: HashMap<String, Vec<u8>> = HashMap::new();
    for p in components {
        let bytes = std::fs::read(p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
        let sha: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        served.insert(sha, bytes);
    }
    let seed = format!("{:?}-{}", Instant::now(), std::process::id());
    let key: [u8; 32] = Sha256::digest(seed.as_bytes()).into();
    wire["artifact_key_b64"] = base64::engine::general_purpose::STANDARD.encode(key).into();
    wire["artifact_answer_cap"] = ANSWER_CAP.into();

    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = Arc::new(Mutex::new(cmd.spawn_owned().expect("spawn restactd as a worker")));
    let (mut stdin, mut stdout, mut stderr) = {
        let mut c = child.lock().expect("child");
        (c.stdin.take().expect("stdin"), c.stdout.take().expect("stdout"), c.stderr.take().expect("stderr"))
    };
    let err_t = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let done = Arc::new(AtomicBool::new(false));
    let watchdog = {
        // Weak, so a panic in this function drops the child, which kills the worker, at once.
        let (child, done) = (Arc::downgrade(&child), done.clone());
        std::thread::spawn(move || {
            let deadline = Instant::now() + RUN_DEADLINE;
            while !done.load(Ordering::Relaxed) {
                if Instant::now() > deadline {
                    if let Some(child) = child.upgrade() {
                        let _ = child.lock().expect("child").kill();
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };

    stdin.write_all(&frame(REQUEST, wire.to_string().as_bytes())).expect("write the request frame");
    let mut entries: HashMap<String, Vec<u8>> = HashMap::new();
    let mut queries = 0;
    let mut reply_frame = Vec::new();
    while let Some((ty, payload)) = read_frame(&mut stdout) {
        match ty {
            QUERY => {
                queries += 1;
                let q: serde_json::Value = serde_json::from_slice(&payload).expect("a query is JSON");
                assert_eq!(q["kind"], "artifact", "the only query a worker with no pairwise subject makes: {q}");
                let id = q["id"].as_u64().expect("query id");
                let sha = q["sha"].as_str().expect("query sha").to_string();
                let (head, tail) = match served.get(&sha) {
                    Some(module) => {
                        let entry = entries.entry(sha).or_insert_with(|| compile_sealed(module, &key));
                        (serde_json::json!({"id": id, "ok": true, "outcome": "entry"}), entry.clone())
                    }
                    None => (serde_json::json!({"id": id, "ok": true, "outcome": "missing"}), Vec::new()),
                };
                let head = head.to_string();
                let mut body = (head.len() as u32).to_be_bytes().to_vec();
                body.extend_from_slice(head.as_bytes());
                body.extend_from_slice(&tail);
                // A worker that exited mid-exchange has nothing to read the answer; the exit status says why.
                if stdin.write_all(&frame(ANSWER, &body)).is_err() {
                    break;
                }
            }
            REPLY => {
                reply_frame = frame(REPLY, &payload);
                break;
            }
            other => panic!("worker stdout: a frame of type {other} that is neither a query nor the reply"),
        }
    }
    drop(stdin);
    // After the reply the worker writes nothing more: a trailing byte is a stdout leak.
    let mut rest = Vec::new();
    let _ = stdout.read_to_end(&mut rest);
    assert!(rest.is_empty(), "worker stdout carried {} bytes after its reply", rest.len());
    // Polled, not waited on under the lock, so the watchdog can still take it to kill a worker that never exits.
    let status = loop {
        if let Some(st) = child.lock().expect("child").try_wait().expect("wait for the worker") {
            break st;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    done.store(true, Ordering::Relaxed);
    let _ = watchdog.join();
    Driven { status, reply_frame, queries, stderr: err_t.join().unwrap_or_default() }
}
